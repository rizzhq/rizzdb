//! A deterministic in-memory file system that models crashes (ADR-0011).
//!
//! Rules:
//! 1. Directory entries map names to file objects. `create`, `remove` and `rename` change the
//!    current entries; `sync_dir` makes them durable.
//! 2. `append` changes a file's current content; `sync` makes it durable.
//! 3. A failed `sync` marks the unsynced bytes *lost*: readable, never durable, zero after a
//!    crash. A failed `sync_dir` leaves pending entries non-durable.
//! 4. [`SimVfs::crash`] keeps a random subset of pending directory operations and, per file, a
//!    length between the durable and current length (at sector boundaries) with each differing
//!    512-byte sector taken from either version. Everything that survives is durable.
//! 5. Faults: [`SimVfs::fail_writes`], [`SimVfs::fail_syncs`]. `sync_data` is `sync` (the
//!    model has no separate metadata); `read_at` reads the current content like `read_all`,
//!    and so do the shared handles of `open_read` (an operation, like `open`).
//! 6. [`SimVfs::halt_after`] stops all operations after a number of calls.
//! 7. A file object no directory entry (current or durable), pending operation or open handle
//!    refers to is freed (long runs must not keep removed checkpoints and segments), found
//!    by per-object reference counts; `sync_dir` replays the pending operations on the
//!    durable entries, so neither scans the directory (an install's time must not grow with
//!    the database's files).
//! 8. `random_u64` draws from its own deterministic PRNG stream derived from the seed
//!    (re-derived from the crash seed after a crash), so salts never shift fault decisions; it is
//!    not an operation for halts or faults.
//! 11. A preallocated file (`Vfs::create_preallocated`) starts as `len` zero bytes;
//!     its appends overwrite them from offset 0 (copy-on-write of shared pages), so a crash
//!     keeps, per differing sector, the durable or the current bytes (rule 4), and a failed sync
//!     loses everything written since the last sync (rule 3).
//! 10. A file's sync handle (`VfsFile::sync_handle`) syncs the same file object as
//!     the file's own `sync_data` (an operation for halts and faults like it) and keeps the
//!     object alive like an open handle.
//! 9. File contents are kept in [`PAGE`]-byte pages shared between the current and the durable
//!    content, so no operation but `read_all` and a crash copy touches a whole file
//!    (whole-file copies under the one mutex would stall the WAL behind checkpoints).
//!
//! **Loom caveat:** `SimVfs` uses `std::sync::Mutex` under `#[cfg(loom)]` (its page-sharing crash
//! model exceeds Loom's state-space budget). Calling `SimVfs` from a `#[cfg(loom)]` model mutates
//! file state outside Loom's causal graph and can cause spurious Store-Load reorderings on adjacent
//! atomics; use `crate::testing::LoomVfs` in Loom concurrency models instead.

use rizzdb_core::FxMap;
#[cfg(all(shuttle, not(loom)))]
use shuttle::sync::{Mutex, MutexGuard};
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
#[cfg(not(all(shuttle, not(loom))))]
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rizzdb_core::{Error, Result};

use crate::vfs::{SyncHandle, Vfs, VfsFile, VfsReadFile};

/// Failure model applied by [`SimVfs::crash_with`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashMode {
    /// Process terminated abruptly (`SIGKILL`) while the OS page cache survived intact: all
    /// unsynced writes and pending directory operations remain visible (respecting bytes already
    /// zeroed by a prior failed sync), producing realistic mid-commit states such as orphan
    /// `KIND_TXN_CHUNK` WAL frames and unflushed memtable/derived state.
    Kill9,
    /// Power loss that discards every unsynced write and pending directory operation, reverting
    /// every file and directory entry to its last synced state.
    PowerLossDropUnsynced,
    /// Power loss that preserves a contiguous prefix of pending directory operations and, per
    /// modified file, a contiguous sector-aligned prefix of unsynced writes.
    PowerLossTornPrefix,
    /// Power loss with independent 50% survival per pending directory operation and per differing
    /// 512-byte sector (the legacy [`SimVfs::crash`] model).
    PowerLossSparseSectors,
}

/// Self-contained deterministic PRNG (`xoshiro256++`, seeded via SplitMix64) so `rizzdb-log`
/// needs no external RNG dependency in production builds.
#[derive(Clone, Debug)]
struct SimRng {
    s: [u64; 4],
}

impl SimRng {
    fn seed_from_u64(seed: u64) -> Self {
        Self::with_stream(seed, 0)
    }

    fn with_stream(seed: u64, stream: u64) -> Self {
        let mut z = seed ^ stream.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut next = || {
            z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut x = z;
            x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            x ^ (x >> 31)
        };
        Self {
            s: [next(), next(), next(), next()],
        }
    }

    fn next_u64(&mut self) -> u64 {
        let result = self.s[0]
            .wrapping_add(self.s[3])
            .rotate_left(23)
            .wrapping_add(self.s[0]);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        result
    }

    fn random_bool(&mut self, p: f64) -> bool {
        if p <= 0.0 {
            return false;
        }
        if p >= 1.0 {
            return true;
        }
        const SCALE: f64 = 1.0 / ((1u64 << 53) as f64);
        ((self.next_u64() >> 11) as f64) * SCALE < p
    }

    fn random_usize_below(&mut self, upper: usize) -> usize {
        debug_assert!(upper > 0);
        let bound = upper as u64;
        let threshold = u64::MAX - (u64::MAX % bound);
        loop {
            let x = self.next_u64();
            if x < threshold {
                return (x % bound) as usize;
            }
        }
    }
}

/// Sector size used for torn writes.
pub const SECTOR: usize = 512;

type FileId = u64;

/// Page size of file contents.
pub const PAGE: usize = 64 * 1024;

/// A file's content in fixed pages: full pages of exactly [`PAGE`] bytes,
/// immutable and shared (`Arc`) between a file's current and durable content, then an owned
/// tail of fewer than [`PAGE`] bytes. Appending never moves earlier bytes, and a sync of an
/// append-only file shares the new full pages and copies only the tail's new bytes, so no
/// operation copies or reallocates a whole file (avoiding whole-file copies of large
/// checkpoint files under the file system's single mutex).
#[derive(Clone, Debug, Default)]
struct Content {
    full: Vec<Arc<Vec<u8>>>,
    tail: Vec<u8>,
}

impl Content {
    fn from_bytes(data: &[u8]) -> Self {
        let mut content = Self::default();
        content.append(data);
        content
    }

    fn len(&self) -> usize {
        self.full.len() * PAGE + self.tail.len()
    }

    fn append(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let n = (PAGE - self.tail.len()).min(data.len());
            if self.tail.capacity() < self.tail.len() + n {
                // Small files grow by doubling; from the second page on a tail takes a whole
                // page at once (growth copies stay within one page either way).
                let want = if self.full.is_empty() {
                    (self.tail.len() + n)
                        .max(self.tail.capacity() * 2)
                        .min(PAGE)
                } else {
                    PAGE
                };
                self.tail.reserve_exact(want - self.tail.len());
            }
            self.tail.extend_from_slice(&data[..n]);
            data = &data[n..];
            if self.tail.len() == PAGE {
                self.full.push(Arc::new(std::mem::take(&mut self.tail)));
            }
        }
    }

    /// Overwrites the bytes at `pos..` with `data` (copying a shared page first), extending the
    /// content past its end; `pos` is at most the length.
    fn write_at(&mut self, pos: usize, data: &[u8]) {
        let len = self.len();
        debug_assert!(pos <= len);
        let mut i = 0;
        while i < data.len() && pos + i < len {
            let at = pos + i;
            let (page, offset) = (at / PAGE, at % PAGE);
            let n = (PAGE - offset).min(data.len() - i).min(len - at);
            let bytes: &mut [u8] = match self.full.get_mut(page) {
                Some(p) => Arc::make_mut(p).as_mut_slice(),
                None => self.tail.as_mut_slice(),
            };
            bytes[offset..offset + n].copy_from_slice(&data[i..i + n]);
            i += n;
        }
        self.append(&data[i..]);
    }

    /// Copies bytes from `start` into `buf` (clamped to the length); returns how many.
    fn read_into(&self, start: usize, buf: &mut [u8]) -> usize {
        let end = start.saturating_add(buf.len()).min(self.len());
        let mut at = start;
        while at < end {
            let (page, offset) = (at / PAGE, at % PAGE);
            let bytes: &[u8] = self.full.get(page).map_or(&self.tail, |p| p.as_slice());
            let n = (bytes.len() - offset).min(end - at);
            buf[at - start..at - start + n].copy_from_slice(&bytes[offset..offset + n]);
            at += n;
        }
        end.saturating_sub(start)
    }

    /// Bytes `start..end` (clamped to the length).
    fn read(&self, start: usize, end: usize) -> Vec<u8> {
        let end = end.min(self.len());
        let mut out = Vec::with_capacity(end.saturating_sub(start));
        let mut at = start;
        while at < end {
            let (page, offset) = (at / PAGE, at % PAGE);
            let bytes: &[u8] = self.full.get(page).map_or(&self.tail, |p| p.as_slice());
            let n = (bytes.len() - offset).min(end - at);
            out.extend_from_slice(&bytes[offset..offset + n]);
            at += n;
        }
        out
    }

    fn to_vec(&self) -> Vec<u8> {
        self.read(0, self.len())
    }

    /// Makes `self` equal to `current`, of which it is a prefix (an append-only file synced
    /// before): shares `current`'s newer full pages and copies its tail's new bytes.
    fn sync_from(&mut self, current: &Content) {
        let k = self.full.len();
        debug_assert!(self.len() <= current.len());
        debug_assert!(
            k == 0
                || Arc::ptr_eq(&self.full[k - 1], &current.full[k - 1])
                || self.full[k - 1] == current.full[k - 1],
            "durable content is a prefix of the current content"
        );
        if current.full.len() > k {
            self.full.extend(current.full[k..].iter().cloned());
            self.tail.clear();
            self.tail.extend_from_slice(&current.tail);
        } else {
            let n = self.tail.len();
            self.tail.extend_from_slice(&current.tail[n..]);
        }
    }

    /// Heap bytes held, counting the full pages `shared` already counts once.
    fn heap_bytes(&self, shared: Option<&Content>) -> usize {
        let pages = self
            .full
            .iter()
            .enumerate()
            .filter(|(i, p)| {
                !shared
                    .and_then(|s| s.full.get(*i))
                    .is_some_and(|q| Arc::ptr_eq(p, q))
            })
            .count();
        pages * PAGE + self.tail.capacity() + self.full.capacity() * std::mem::size_of::<usize>()
    }
}

#[derive(Clone, Debug, Default)]
struct FileObj {
    name: String,
    current: Content,
    durable: Content,
    /// Byte ranges of `current` that a failed sync made un-persistable.
    lost: Vec<Range<usize>>,
    /// A preallocated file: the lowest offset written since the last successful sync.
    dirty_from: Option<usize>,
}

impl FileObj {
    /// Appends `data` (at the handle's write position for a preallocated file).
    fn write(&mut self, write_pos: &mut Option<usize>, data: &[u8]) {
        match write_pos.as_mut() {
            Some(pos) => {
                self.current.write_at(*pos, data);
                self.dirty_from = Some(self.dirty_from.map_or(*pos, |d| d.min(*pos)));
                *pos += data.len();
            }
            None => self.current.append(data),
        }
    }

    /// Current content with lost bytes zeroed: what a sync could ever persist.
    fn persistable(&self) -> Content {
        if self.lost.is_empty() {
            return self.current.clone();
        }
        let mut data = self.current.to_vec();
        for r in &self.lost {
            data[r.clone()].fill(0);
        }
        Content::from_bytes(&data)
    }
}

#[derive(Clone, Debug)]
enum DirOp {
    Create {
        name: String,
        id: FileId,
    },
    Remove {
        name: String,
    },
    Rename {
        from: String,
        to: String,
        id: FileId,
    },
}

fn apply_dir_op(entries: &mut BTreeMap<String, FileId>, op: &DirOp) {
    match op {
        DirOp::Create { name, id } => {
            entries.insert(name.clone(), *id);
        }
        DirOp::Remove { name } => {
            entries.remove(name);
        }
        DirOp::Rename { from, to, id } => {
            // Only the file object that was renamed moves; a different object under `from`
            // (because earlier operations were lost) stays where it is.
            if entries.get(from) == Some(id) {
                entries.remove(from);
                entries.insert(to.clone(), *id);
            }
        }
    }
}

/// Callback invoked outside [`SimVfs`]'s mutex whenever an injected I/O delay or stall fires
/// (for example advancing a `SimClock` without sleeping; `ADR-0011`).
pub type IoDelayHook = Arc<dyn Fn(&'static str, &str, Duration) + Send + Sync>;

#[derive(Clone)]
struct DebugDelayHook(IoDelayHook);

impl std::fmt::Debug for DebugDelayHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IoDelayHook(..)")
    }
}

#[derive(Clone, Debug, Default)]
struct ExtraFaults {
    enospc: bool,
    max_bytes: Option<usize>,
    max_open_handles: Option<usize>,
    io_delay: Duration,
    io_stall_prefix: Option<String>,
    io_stall_delay: Duration,
    io_delay_hook: Option<DebugDelayHook>,
    total_injected_delay: Duration,
    fail_creates: f64,
    fail_create_prefix: Option<String>,
    fail_renames: f64,
    fail_rename_prefix: Option<String>,
    fail_reads: f64,
    fail_read_prefix: Option<String>,
    fail_opens: f64,
    fail_open_prefix: Option<String>,
    fail_syncs_survived: f64,
    fail_sync_survived_prefix: Option<String>,
    halt_trigger: Option<(&'static str, String)>,
}

#[derive(Debug)]
struct Inner {
    files: FxMap<FileId, FileObj>,
    next_id: FileId,
    current: BTreeMap<String, FileId>,
    durable: BTreeMap<String, FileId>,
    pending: Vec<DirOp>,
    rng: SimRng,
    /// Source of `random_u64`, separate from `rng` (rule 8).
    random: SimRng,
    fail_writes: f64,
    fail_syncs: f64,
    fail_sync_prefix: Option<String>,
    extra: ExtraFaults,
    ops: u64,
    halt_after: Option<u64>,
    /// A [`Vfs::lock`] guard of this file system is alive (ADR-0038). Not part of the
    /// crash model: [`SimVfs::crash`] returns an unlocked instance (the process died).
    locked: bool,
    /// Open handles per file object.
    handles: FxMap<FileId, usize>,
    /// Per file object, the directory entries (current and durable) and pending
    /// `Create` and `Rename` operations that refer to it; a file object whose count and
    /// handles are both zero is freed (rule 7) without a scan of every file.
    refs: FxMap<FileId, u32>,
    /// Bytes ever appended, per file name.
    appended: BTreeMap<String, u64>,
    /// Hold measurement ([`SimVfs::measure_holds`]): the operation in
    /// progress and the longest hold of the file system's mutex since the last take.
    holds: HoldLog,
}

/// The longest hold of the [`SimVfs`] mutex, or the longest wait for it (measurement only).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SimHold {
    /// How long the mutex was held, from its acquisition to its release (the wait for it
    /// excluded); for a wait, how long the operation waited before it acquired the mutex.
    pub duration: Duration,
    /// The operation (`append`, `sync_data`, `close`, ...; `other` for helpers).
    pub op: &'static str,
    /// The file it was on (empty for directory operations).
    pub file: String,
    /// The file's current length after the operation (0 if none).
    pub len: usize,
}

#[derive(Debug, Default)]
struct HoldLog {
    /// Labels are recorded only while measuring.
    on: bool,
    op: &'static str,
    file: String,
    len: usize,
    longest: SimHold,
    longest_wait: SimHold,
}

/// The longest hold and the longest wait of a measurement window
/// ([`SimVfs::take_holds`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SimHolds {
    /// The longest hold: from the acquisition of the mutex to its release, so a hold never
    /// includes the time its operation waited.
    pub hold: SimHold,
    /// The longest wait for the mutex, labelled with the waiting operation.
    pub wait: SimHold,
}

impl HoldLog {
    fn label(&mut self, op: &'static str, file: &str) {
        if self.on {
            self.op = op;
            self.file.clear();
            self.file.push_str(file);
            self.len = 0;
        }
    }
}

impl Inner {
    /// Frees file objects nothing refers to any more (rule 7).
    fn add_ref(&mut self, id: FileId) {
        *self.refs.entry(id).or_default() += 1;
    }

    /// Drops one reference to `id`, freeing the file object if nothing refers to it any more.
    fn drop_ref(&mut self, id: FileId) {
        let Some(n) = self.refs.get_mut(&id) else {
            return;
        };
        *n -= 1;
        if *n == 0 {
            self.refs.remove(&id);
            self.free_if_unreferenced(id);
        }
    }

    /// Frees `id` if no directory entry, pending operation or open handle refers to it (rule
    /// 7).
    fn free_if_unreferenced(&mut self, id: FileId) {
        if !self.refs.contains_key(&id) && !self.handles.contains_key(&id) {
            self.files.remove(&id);
        }
    }

    /// The reference counts of a file system whose current and durable entries are `entries`
    /// and that has no pending operation.
    fn refs_of(entries: &BTreeMap<String, FileId>) -> FxMap<FileId, u32> {
        let mut refs = FxMap::new();
        for id in entries.values() {
            *refs.entry(*id).or_default() += 2;
        }
        refs
    }

    /// `sync_dir`'s effect: the pending operations applied to the durable entries in order
    /// (which makes them equal the current ones), each adjusting the reference counts.
    fn apply_pending(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        for op in &pending {
            match op {
                DirOp::Create { name, id } => {
                    self.add_ref(*id);
                    if let Some(old) = self.durable.insert(name.clone(), *id) {
                        self.drop_ref(old);
                    }
                }
                DirOp::Remove { name } => {
                    if let Some(old) = self.durable.remove(name) {
                        self.drop_ref(old);
                    }
                }
                DirOp::Rename { from, to, id } => {
                    if self.durable.get(from) == Some(id) {
                        self.durable.remove(from);
                        if let Some(old) = self.durable.insert(to.clone(), *id) {
                            self.drop_ref(old);
                        }
                    }
                }
            }
        }
        for op in &pending {
            if let DirOp::Create { id, .. } | DirOp::Rename { id, .. } = op {
                self.drop_ref(*id);
            }
        }
        debug_assert_eq!(
            self.durable, self.current,
            "pending operations replay the directory"
        );
    }
}

/// Simulated file system. Clones share the same state.
#[derive(Clone, Debug)]
pub struct SimVfs {
    inner: Arc<Mutex<Inner>>,
    /// [`SimVfs::measure_holds`]: read before taking the mutex.
    measure: Arc<AtomicBool>,
    #[cfg(test)]
    hold_clock: Option<(Arc<std::sync::atomic::AtomicU64>, Arc<AtomicBool>)>,
}

#[derive(Clone, Debug)]
enum HoldInstant {
    Real(Instant),
    #[cfg(test)]
    Sim {
        at_nanos: u64,
        clock: Arc<std::sync::atomic::AtomicU64>,
    },
}

impl HoldInstant {
    fn elapsed(&self) -> Duration {
        match self {
            Self::Real(t) => t.elapsed(),
            #[cfg(test)]
            Self::Sim { at_nanos, clock } => {
                let end =
                    clock.fetch_add(1_000_000, std::sync::atomic::Ordering::AcqRel) + 1_000_000;
                Duration::from_nanos(end.saturating_sub(*at_nanos))
            }
        }
    }

    fn since(&self, earlier: &Self) -> Duration {
        match (self, earlier) {
            (Self::Real(now), Self::Real(then)) => *now - *then,
            #[cfg(test)]
            (Self::Sim { at_nanos: now, .. }, Self::Sim { at_nanos: then, .. }) => {
                Duration::from_nanos(now.saturating_sub(*then))
            }
            #[cfg(test)]
            _ => unreachable!("hold instants come from the same SimVfs clock"),
        }
    }
}

/// The file system's mutex guard; while measuring, records the hold and the wait before it
/// when dropped (before the release), and dispatches any injected I/O delay hook strictly after
/// releasing the mutex so clock wakes never invert lock order.
struct Held<'a> {
    guard: Option<MutexGuard<'a, Inner>>,
    /// The acquisition (taken after the mutex was acquired) and the wait before it.
    started: Option<(HoldInstant, Duration)>,
    /// Deferred `(hook, op, file, delay)` invoked after `guard` drops.
    pending_delay: Option<(IoDelayHook, &'static str, String, Duration)>,
}

impl std::ops::Deref for Held<'_> {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        self.guard.as_ref().expect("Held guard live")
    }
}

impl std::ops::DerefMut for Held<'_> {
    fn deref_mut(&mut self) -> &mut Inner {
        self.guard.as_mut().expect("Held guard live")
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if let Some(mut guard) = self.guard.take() {
            if let Some((ref acquired, waited)) = self.started {
                let duration = acquired.elapsed();
                let log = &mut guard.holds;
                if log.on {
                    let label = |duration| SimHold {
                        duration,
                        op: log.op,
                        file: log.file.clone(),
                        len: log.len,
                    };
                    if duration > log.longest.duration {
                        log.longest = label(duration);
                    }
                    if waited > log.longest_wait.duration {
                        log.longest_wait = label(waited);
                    }
                }
            }
            drop(guard);
        }
        if let Some((hook, op, file, delay)) = self.pending_delay.take() {
            hook(op, &file, delay);
        }
    }
}

impl SimVfs {
    /// An empty file system whose random choices derive from `seed`.
    pub fn new(seed: u64) -> Self {
        Self::from_inner(Inner {
            files: FxMap::new(),
            next_id: 0,
            current: BTreeMap::new(),
            durable: BTreeMap::new(),
            refs: FxMap::new(),
            pending: Vec::new(),
            rng: SimRng::seed_from_u64(seed),
            random: random_stream(seed),
            fail_writes: 0.0,
            fail_syncs: 0.0,
            fail_sync_prefix: None,
            extra: ExtraFaults::default(),
            ops: 0,
            halt_after: None,
            locked: false,
            handles: FxMap::new(),
            appended: BTreeMap::new(),
            holds: HoldLog::default(),
        })
    }

    fn from_inner(inner: Inner) -> Self {
        Self {
            // lock: leaf (SimVfs internal state)
            inner: Arc::new(Mutex::new(inner)),
            measure: Arc::default(),
            #[cfg(test)]
            hold_clock: None,
        }
    }

    #[cfg(test)]
    fn with_hold_clock(
        mut self,
        clock: Arc<std::sync::atomic::AtomicU64>,
        asked: Arc<AtomicBool>,
    ) -> Self {
        self.hold_clock = Some((clock, asked));
        self
    }

    #[allow(clippy::disallowed_methods)] // measurement only
    fn now(&self, signal_ask: bool) -> HoldInstant {
        #[cfg(test)]
        if let Some((clock, asked)) = &self.hold_clock {
            let at_nanos = clock.load(std::sync::atomic::Ordering::Acquire);
            if signal_ask {
                asked.store(true, std::sync::atomic::Ordering::Release);
            }
            return HoldInstant::Sim {
                at_nanos,
                clock: Arc::clone(clock),
            };
        }
        let _ = signal_ask;
        HoldInstant::Real(Instant::now())
    }

    fn state(&self) -> Held<'_> {
        let asked = self.measure.load(Relaxed).then(|| self.now(true));
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The hold starts at the acquisition: the wait is recorded apart (H1).
        let started = asked.map(|asked| {
            let acquired = self.now(false);
            let waited = acquired.since(&asked);
            (acquired, waited)
        });
        if started.is_some() {
            guard.holds.label("other", "");
        }
        Held {
            guard: Some(guard),
            started,
            pending_delay: None,
        }
    }

    /// **Measurement only**: times every hold of the file system's mutex
    /// while on, and every wait for it, keeping the longest of each ([`SimVfs::take_holds`]).
    /// Every operation of every file serializes on that one mutex, so a long hold delays every
    /// other file's operations, the WAL's included; that delay is the waiter's wait, not part
    /// of its hold.
    pub fn measure_holds(&self, on: bool) {
        self.state().holds.on = on;
        self.measure.store(on, Relaxed);
    }

    /// The longest hold and the longest wait since the previous call (or since
    /// [`SimVfs::measure_holds`]), and resets both.
    pub fn take_holds(&self) -> SimHolds {
        let mut held = self.state();
        held.started = None; // this hold is not measured
        SimHolds {
            hold: std::mem::take(&mut held.holds.longest),
            wait: std::mem::take(&mut held.holds.longest_wait),
        }
    }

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
        self.state().fail_sync_prefix = Some(prefix.to_owned());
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
        self.state().extra.fail_sync_survived_prefix = Some(prefix.to_owned());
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
        self.state().extra.fail_create_prefix = Some(prefix.to_owned());
    }

    /// Makes `rename` fail with probability `p`.
    pub fn fail_renames(&self, p: f64) {
        self.state().extra.fail_renames = p;
    }

    /// Makes every `rename` where `from` or `to` starts with `prefix` fail.
    pub fn fail_renames_matching(&self, prefix: &str) {
        self.state().extra.fail_rename_prefix = Some(prefix.to_owned());
    }

    /// Makes `read_all`, `read_at`, and `read_into` fail with probability `p`.
    pub fn fail_reads(&self, p: f64) {
        self.state().extra.fail_reads = p;
    }

    /// Makes every read of a file whose current name starts with `prefix` fail.
    pub fn fail_reads_matching(&self, prefix: &str) {
        self.state().extra.fail_read_prefix = Some(prefix.to_owned());
    }

    /// Makes `open` and `open_read` fail with probability `p`.
    pub fn fail_opens(&self, p: f64) {
        self.state().extra.fail_opens = p;
    }

    /// Makes every `open` / `open_read` of a file whose name starts with `prefix` fail.
    pub fn fail_opens_matching(&self, prefix: &str) {
        self.state().extra.fail_open_prefix = Some(prefix.to_owned());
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
        inner.fail_sync_prefix = None;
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

    /// Whether a halt has been reached.
    pub fn halted(&self) -> bool {
        let inner = self.state();
        inner.halt_after.is_some_and(|h| inner.ops >= h)
    }

    /// The file system that might exist after a crash now. Everything in it is durable, and it
    /// has no faults or halt configured.
    ///
    /// Equivalent to [`SimVfs::crash_with`] using [`CrashMode::PowerLossSparseSectors`].
    pub fn crash(&self, seed: u64) -> SimVfs {
        self.crash_with(seed, CrashMode::PowerLossSparseSectors)
    }

    /// The file system that might exist after a crash under `mode`. Everything in the returned
    /// `SimVfs` is durable, unlocked, and has no faults or halt configured.
    pub fn crash_with(&self, seed: u64, mode: CrashMode) -> SimVfs {
        let inner = self.state();
        let mut rng = SimRng::seed_from_u64(seed);
        let mut entries = match mode {
            CrashMode::Kill9 => inner.current.clone(),
            CrashMode::PowerLossDropUnsynced => inner.durable.clone(),
            CrashMode::PowerLossTornPrefix => {
                let mut e = inner.durable.clone();
                let keep = rng.random_usize_below(inner.pending.len() + 1);
                for op in &inner.pending[..keep] {
                    apply_dir_op(&mut e, op);
                }
                e
            }
            CrashMode::PowerLossSparseSectors => {
                let mut e = inner.durable.clone();
                for op in &inner.pending {
                    if rng.random_bool(0.5) {
                        apply_dir_op(&mut e, op);
                    }
                }
                e
            }
        };
        // Avoid unused-mut warning across match arms.
        let _ = &mut entries;
        let mut files = FxMap::new();
        for (name, id) in &entries {
            if files.contains_key(id) {
                continue;
            }
            let file = &inner.files[id];
            let content = match mode {
                CrashMode::Kill9 => file.persistable().to_vec(),
                CrashMode::PowerLossDropUnsynced => file.durable.to_vec(),
                CrashMode::PowerLossTornPrefix => crash_content_torn_prefix(
                    &file.durable.to_vec(),
                    &file.persistable().to_vec(),
                    &mut rng,
                ),
                CrashMode::PowerLossSparseSectors => crash_content(
                    &file.durable.to_vec(),
                    &file.persistable().to_vec(),
                    &mut rng,
                ),
            };
            let content = Content::from_bytes(&content);
            files.insert(
                *id,
                FileObj {
                    name: name.clone(),
                    current: content.clone(),
                    durable: content,
                    lost: Vec::new(),
                    dirty_from: None,
                },
            );
        }
        Self::from_inner(Inner {
            files,
            next_id: inner.next_id,
            refs: Inner::refs_of(&entries),
            current: entries.clone(),
            durable: entries,
            pending: Vec::new(),
            rng: SimRng::seed_from_u64(rng.next_u64()),
            random: random_stream(seed),
            fail_writes: 0.0,
            fail_syncs: 0.0,
            fail_sync_prefix: None,
            extra: ExtraFaults::default(),
            ops: 0,
            halt_after: None,
            locked: false,
            handles: FxMap::new(),
            appended: BTreeMap::new(),
            holds: HoldLog::default(),
        })
    }

    /// Bytes ever appended to files whose name starts with `prefix` (write amplification).
    pub fn appended_bytes(&self, prefix: &str) -> u64 {
        let inner = self.state();
        inner
            .appended
            .range(prefix.to_owned()..)
            .take_while(|(name, _)| name.starts_with(prefix))
            .map(|(_, n)| n)
            .sum()
    }

    /// Bytes ever appended to files whose name ends with `suffix` (used for bytes per source,
    /// such as `.sys` and `.idx`).
    pub fn appended_bytes_ending(&self, suffix: &str) -> u64 {
        let inner = self.state();
        inner
            .appended
            .iter()
            .filter(|(name, _)| name.ends_with(suffix))
            .map(|(_, n)| n)
            .sum()
    }

    /// Open handles of files whose current name ends with `suffix` (e.g. open `.run` handles).
    pub fn open_handles_ending(&self, suffix: &str) -> usize {
        let inner = self.state();
        inner
            .current
            .iter()
            .filter(|(name, _)| name.ends_with(suffix))
            .map(|(_, id)| inner.handles.get(id).copied().unwrap_or(0))
            .sum()
    }

    /// Bytes held in memory by file contents (current and durable copies).
    pub fn resident_bytes(&self) -> usize {
        let inner = self.state();
        inner
            .files
            .values()
            .map(|f| f.current.len() + f.durable.len())
            .sum()
    }

    /// Bytes of all durable names' durable contents (test helper): what a crash right now
    /// would keep at most.
    pub fn durable_bytes(&self) -> usize {
        let inner = self.state();
        inner
            .durable
            .values()
            .map(|id| inner.files[id].durable.len())
            .sum()
    }

    /// Heap bytes the file objects' buffers hold, including growth slack (test helper; for
    /// subtracting the simulated file system from heap measurements).
    pub fn heap_bytes(&self) -> usize {
        let inner = self.state();
        inner
            .files
            .values()
            .map(|f| f.current.heap_bytes(None) + f.durable.heap_bytes(Some(&f.current)))
            .sum()
    }

    /// Number of file objects held (test helper).
    pub fn file_objects(&self) -> usize {
        self.state().files.len()
    }

    /// Durable content of `name` (test helper); `None` if the name is not durable.
    pub fn durable_content(&self, name: &str) -> Option<Vec<u8>> {
        let inner = self.state();
        inner
            .durable
            .get(name)
            .map(|id| inner.files[id].durable.to_vec())
    }

    /// Replaces the content of an existing file, current and durable (test helper for
    /// corruption tests).
    pub fn overwrite(&self, name: &str, data: Vec<u8>) {
        let mut inner = self.state();
        let id = inner.current[name];
        let file = inner.files.get_mut(&id).expect("file exists");
        file.current = Content::from_bytes(&data);
        file.durable = file.current.clone();
        file.lost.clear();
    }

    /// Counts a call, arms any configured I/O latency/stall hook to fire after the mutex drops,
    /// and fails if halted (or if `halt_on_next` matches this call).
    fn begin(held: &mut Held<'_>, op: &'static str, file: &str) -> Result<()> {
        let mut delay = held.extra.io_delay;
        if !held.extra.io_stall_delay.is_zero()
            && held
                .extra
                .io_stall_prefix
                .as_deref()
                .is_some_and(|pfx| file.starts_with(pfx))
        {
            delay = delay.saturating_add(held.extra.io_stall_delay);
        }
        if !delay.is_zero() {
            held.extra.total_injected_delay = held.extra.total_injected_delay.saturating_add(delay);
            if let Some(hook) = held.extra.io_delay_hook.as_ref() {
                held.pending_delay = Some((Arc::clone(&hook.0), op, file.to_owned(), delay));
            }
        }
        held.holds.label(op, file);
        held.ops += 1;
        if held.halt_after.is_none()
            && held
                .extra
                .halt_trigger
                .as_ref()
                .is_some_and(|(want_op, pfx)| {
                    (want_op.is_empty() || *want_op == op) && file.starts_with(pfx)
                })
        {
            held.extra.halt_trigger = None;
            held.halt_after = Some(held.ops - 1);
        }
        if held.halt_after.is_some_and(|h| held.ops > h) {
            return Err(Error::Io {
                op,
                file: file.to_owned(),
                message: "halted".to_owned(),
            });
        }
        Ok(())
    }

    fn check_fd_limit(inner: &Inner, op: &'static str, file: &str) -> Result<()> {
        if let Some(limit) = inner.extra.max_open_handles {
            let open: usize = inner.handles.values().sum();
            if open >= limit {
                return Err(Error::Io {
                    op,
                    file: file.to_owned(),
                    message: format!("too many open files (EMFILE: {open}/{limit})"),
                });
            }
        }
        Ok(())
    }

    fn current_total_bytes(inner: &Inner) -> usize {
        inner.files.values().map(|f| f.current.len()).sum()
    }

    fn check_space(inner: &Inner, op: &'static str, file: &str, add_bytes: usize) -> Result<()> {
        if inner.extra.enospc
            || inner.extra.max_bytes.is_some_and(|limit| {
                Self::current_total_bytes(inner).saturating_add(add_bytes) > limit
            })
        {
            return Err(Error::Io {
                op,
                file: file.to_owned(),
                message: "no space left on device (ENOSPC)".to_owned(),
            });
        }
        Ok(())
    }

    fn check_fault(
        rng: &mut SimRng,
        p: f64,
        prefix: Option<&str>,
        match_names: &[&str],
        op: &'static str,
        file: &str,
    ) -> Result<()> {
        let matched = prefix.is_some_and(|pfx| match_names.iter().any(|n| n.starts_with(pfx)));
        if matched || (p > 0.0 && rng.random_bool(p)) {
            return Err(Error::Io {
                op,
                file: file.to_owned(),
                message: "injected".to_owned(),
            });
        }
        Ok(())
    }
}

/// The `random_u64` stream for `seed`: the same seed as the fault RNG, on an independent stream.
fn random_stream(seed: u64) -> SimRng {
    SimRng::with_stream(seed, 1)
}

/// Content after a crash: a length among the durable length, the current length and the sector
/// boundaries between them; each differing sector from either version; absent bytes zero.
fn crash_content(durable: &[u8], current: &[u8], rng: &mut SimRng) -> Vec<u8> {
    if durable == current {
        return durable.to_vec();
    }
    let (lo, hi) = (
        durable.len().min(current.len()),
        durable.len().max(current.len()),
    );
    let mut lengths = vec![lo];
    let mut b = lo / SECTOR * SECTOR + SECTOR;
    while b < hi {
        lengths.push(b);
        b += SECTOR;
    }
    lengths.push(hi);
    let len = lengths[rng.random_usize_below(lengths.len())];
    let byte = |v: &[u8], i: usize| v.get(i).copied().unwrap_or(0);
    let mut out = vec![0; len];
    for start in (0..len).step_by(SECTOR) {
        let end = (start + SECTOR).min(len);
        let same = (start..end).all(|i| byte(durable, i) == byte(current, i));
        let source = if same || rng.random_bool(0.5) {
            durable
        } else {
            current
        };
        for (i, slot) in out[start..end].iter_mut().enumerate() {
            *slot = byte(source, start + i);
        }
    }
    out
}

/// Content after a torn-prefix power loss: preserves a contiguous prefix of unsynced writes up to
/// a sector boundary (or `durable`/`current` length), handling both append-only files and
/// preallocated in-place writes.
fn crash_content_torn_prefix(durable: &[u8], current: &[u8], rng: &mut SimRng) -> Vec<u8> {
    if durable == current {
        return durable.to_vec();
    }
    let (lo, hi) = (
        durable.len().min(current.len()),
        durable.len().max(current.len()),
    );
    let mut lengths = vec![lo];
    let mut b = lo / SECTOR * SECTOR + SECTOR;
    while b < hi {
        lengths.push(b);
        b += SECTOR;
    }
    lengths.push(hi);
    let len = lengths[rng.random_usize_below(lengths.len())];
    if current.len() > durable.len() && current.starts_with(durable) {
        return current[..len].to_vec();
    }

    let mut first_diff = len;
    let mut last_diff = 0;
    let byte = |v: &[u8], i: usize| v.get(i).copied().unwrap_or(0);
    for i in 0..len {
        if byte(durable, i) != byte(current, i) {
            first_diff = first_diff.min(i);
            last_diff = i + 1;
        }
    }
    let cut = if first_diff >= last_diff {
        len
    } else {
        let mut cuts = vec![first_diff];
        let mut c = first_diff / SECTOR * SECTOR + SECTOR;
        while c < last_diff {
            cuts.push(c);
            c += SECTOR;
        }
        cuts.push(last_diff);
        cuts[rng.random_usize_below(cuts.len())]
    };

    let mut out = vec![0; len];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = if i < cut {
            byte(current, i)
        } else {
            byte(durable, i)
        };
    }
    out
}

impl SimVfs {
    fn create_sim_file(&self, name: &str, write_pos: Option<usize>) -> Result<SimFile> {
        let mut inner = self.state();
        Self::begin(&mut inner, "create", name)?;
        Self::check_fd_limit(&inner, "create", name)?;
        Self::check_space(&inner, "create", name, 0)?;
        let (p, pfx) = (
            inner.extra.fail_creates,
            inner.extra.fail_create_prefix.clone(),
        );
        Self::check_fault(&mut inner.rng, p, pfx.as_deref(), &[name], "create", name)?;
        if inner.current.contains_key(name) {
            return Err(Error::Io {
                op: "create",
                file: name.to_owned(),
                message: "exists".to_owned(),
            });
        }
        let id = inner.next_id;
        inner.next_id += 1;
        inner.files.insert(
            id,
            FileObj {
                name: name.to_owned(),
                ..FileObj::default()
            },
        );
        inner.current.insert(name.to_owned(), id);
        inner.add_ref(id);
        inner.pending.push(DirOp::Create {
            name: name.to_owned(),
            id,
        });
        inner.add_ref(id);
        *inner.handles.entry(id).or_default() += 1;
        Ok(SimFile {
            vfs: self.clone(),
            id,
            write_pos,
        })
    }
}

impl Vfs for SimVfs {
    fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        Ok(Box::new(self.create_sim_file(name, None)?))
    }

    fn create_preallocated(&self, name: &str, len: u64) -> Result<Box<dyn VfsFile>> {
        let len_usize = usize::try_from(len).map_err(|_| Error::Io {
            op: "preallocate",
            file: name.to_owned(),
            message: "preallocation size overflows usize".to_owned(),
        })?;
        Self::check_space(&self.state(), "preallocate", name, len_usize)?;
        let mut file = self.create_sim_file(name, Some(0))?;
        let mut inner = self.state();
        Self::begin(&mut inner, "preallocate", name)?;
        if let Err(e) = Self::check_space(&inner, "preallocate", name, len_usize) {
            drop(inner);
            drop(file);
            let _ = self.remove(name);
            return Err(e);
        }
        let len = len_usize;
        let id = file.id;
        *inner.appended.entry(name.to_owned()).or_default() += len as u64;
        let obj = inner.files.get_mut(&id).expect("just created");
        obj.current = Content::from_bytes(&vec![0; len]);
        obj.dirty_from = Some(0);
        drop(inner);
        file.write_pos = Some(0);
        Ok(Box::new(file))
    }

    fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        let mut inner = self.state();
        Self::begin(&mut inner, "open", name)?;
        Self::check_fd_limit(&inner, "open", name)?;
        let (p, pfx) = (inner.extra.fail_opens, inner.extra.fail_open_prefix.clone());
        Self::check_fault(&mut inner.rng, p, pfx.as_deref(), &[name], "open", name)?;
        let id = *inner.current.get(name).ok_or_else(|| Error::Io {
            op: "open",
            file: name.to_owned(),
            message: "not found".to_owned(),
        })?;
        *inner.handles.entry(id).or_default() += 1;
        Ok(Box::new(SimFile {
            vfs: self.clone(),
            id,
            write_pos: None,
        }))
    }

    fn open_read(&self, name: &str) -> Result<Box<dyn VfsReadFile>> {
        let mut inner = self.state();
        Self::begin(&mut inner, "open_read", name)?;
        Self::check_fd_limit(&inner, "open_read", name)?;
        let (p, pfx) = (inner.extra.fail_opens, inner.extra.fail_open_prefix.clone());
        Self::check_fault(
            &mut inner.rng,
            p,
            pfx.as_deref(),
            &[name],
            "open_read",
            name,
        )?;
        let id = *inner.current.get(name).ok_or_else(|| Error::Io {
            op: "open_read",
            file: name.to_owned(),
            message: "not found".to_owned(),
        })?;
        *inner.handles.entry(id).or_default() += 1;
        Ok(Box::new(SimFile {
            vfs: self.clone(),
            id,
            write_pos: None,
        }))
    }

    fn list(&self) -> Result<Vec<String>> {
        let mut inner = self.state();
        Self::begin(&mut inner, "list", "")?;
        Ok(inner.current.keys().cloned().collect())
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        let mut inner = self.state();
        Self::begin(&mut inner, "rename", from)?;
        let (p, pfx) = (
            inner.extra.fail_renames,
            inner.extra.fail_rename_prefix.clone(),
        );
        Self::check_fault(
            &mut inner.rng,
            p,
            pfx.as_deref(),
            &[from, to],
            "rename",
            from,
        )?;
        let id = inner.current.remove(from).ok_or_else(|| Error::Io {
            op: "rename",
            file: from.to_owned(),
            message: "not found".to_owned(),
        })?;
        if let Some(obj) = inner.files.get_mut(&id) {
            obj.name = to.to_owned();
        }
        if let Some(old) = inner.current.insert(to.to_owned(), id) {
            inner.drop_ref(old);
        }
        inner.pending.push(DirOp::Rename {
            from: from.to_owned(),
            to: to.to_owned(),
            id,
        });
        inner.add_ref(id);
        Ok(())
    }

    fn remove(&self, name: &str) -> Result<()> {
        let mut inner = self.state();
        Self::begin(&mut inner, "remove", name)?;
        let Some(id) = inner.current.remove(name) else {
            return Err(Error::Io {
                op: "remove",
                file: name.to_owned(),
                message: "not found".to_owned(),
            });
        };
        inner.pending.push(DirOp::Remove {
            name: name.to_owned(),
        });
        inner.drop_ref(id);
        Ok(())
    }

    fn sync_dir(&self) -> Result<()> {
        let mut inner = self.state();
        Self::begin(&mut inner, "sync_dir", "")?;
        let p_survived = inner.extra.fail_syncs_survived;
        if p_survived > 0.0 && inner.rng.random_bool(p_survived) {
            inner.apply_pending();
            return Err(Error::Io {
                op: "sync_dir",
                file: String::new(),
                message: "injected (data survived)".to_owned(),
            });
        }
        let p = inner.fail_syncs;
        if p > 0.0 && inner.rng.random_bool(p) {
            return Err(Error::Io {
                op: "sync_dir",
                file: String::new(),
                message: "injected".to_owned(),
            });
        }
        inner.apply_pending();
        Ok(())
    }

    fn random_u64(&self) -> u64 {
        self.state().random.next_u64()
    }

    /// The `locked` flag of the shared state: clones behave as processes on one directory. Not
    /// an operation of the crash model (no file, not counted, never halted).
    fn lock(&self) -> Result<Box<dyn crate::vfs::VfsLock>> {
        let mut inner = self.state();
        if inner.locked {
            return Err(Error::DatabaseLocked {
                message: "the simulated directory is locked by another engine".to_owned(),
            });
        }
        inner.locked = true;
        Ok(Box::new(SimLock {
            inner: self.inner.clone(),
        }))
    }

    fn exists(&self, name: &str) -> Result<bool> {
        let mut inner = self.state();
        Self::begin(&mut inner, "exists", name)?;
        Ok(inner.current.contains_key(name))
    }

    /// A copy of the source's **durable** content (ADR-0038 decision 3; spec decision 10: no
    /// link model): one operation here, then `dest`'s `create`, appends and `sync`, so the
    /// copy's bytes are durable in `dest` and its directory entry stays pending until
    /// `dest.sync_dir()`. The durable pages are shared under the mutex (no whole-file copy,
    /// rule 9) and copied out after it is released. Returns `len`.
    ///
    /// # Errors
    ///
    /// `Io` if `name` is missing or has fewer than `len` durable bytes (exporting unsynced
    /// bytes is a caller bug), and `dest`'s errors.
    fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
        let durable = {
            let mut inner = self.state();
            Self::begin(&mut inner, "export", name)?;
            let id = *inner.current.get(name).ok_or_else(|| Error::Io {
                op: "export",
                file: name.to_owned(),
                message: "not found".to_owned(),
            })?;
            inner.files[&id].durable.clone()
        };
        let want = usize::try_from(len).unwrap_or(usize::MAX);
        if durable.len() < want {
            return Err(Error::Io {
                op: "export",
                file: name.to_owned(),
                message: format!("{} durable bytes, {len} to export", durable.len()),
            });
        }
        let mut out = dest.create(to)?;
        let mut at = 0;
        while at < want {
            let end = (at + PAGE).min(want);
            out.append(&durable.read(at, end))?;
            at = end;
        }
        out.sync()?;
        Ok(len)
    }
}

/// [`SimVfs`]'s lock guard: clears the flag of the state it was taken on (a crashed instance
/// has its own, unlocked state).
struct SimLock {
    inner: Arc<Mutex<Inner>>,
}

impl crate::vfs::VfsLock for SimLock {}

impl Drop for SimLock {
    fn drop(&mut self) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .locked = false;
    }
}

struct SimFile {
    vfs: SimVfs,
    id: FileId,
    /// Per-handle write cursor for `create_preallocated`; `None` appends at EOF.
    write_pos: Option<usize>,
}

impl VfsFile for SimFile {
    fn len(&self) -> Result<u64> {
        let mut inner = self.vfs.state();
        let name = inner.files[&self.id].name.clone();
        SimVfs::begin(&mut inner, "len", &name)?;
        Ok(inner.files[&self.id].current.len() as u64)
    }

    fn read_all(&self) -> Result<Vec<u8>> {
        let mut inner = self.vfs.state();
        let name = inner.files[&self.id].name.clone();
        SimVfs::begin(&mut inner, "read", &name)?;
        let (p, pfx) = (inner.extra.fail_reads, inner.extra.fail_read_prefix.clone());
        SimVfs::check_fault(&mut inner.rng, p, pfx.as_deref(), &[&name], "read", &name)?;
        Ok(inner.files[&self.id].current.to_vec())
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let mut inner = self.vfs.state();
        let name = inner.files[&self.id].name.clone();
        SimVfs::begin(&mut inner, "read_at", &name)?;
        let (p, pfx) = (inner.extra.fail_reads, inner.extra.fail_read_prefix.clone());
        SimVfs::check_fault(
            &mut inner.rng,
            p,
            pfx.as_deref(),
            &[&name],
            "read_at",
            &name,
        )?;
        let current = &inner.files[&self.id].current;
        let start = usize::try_from(offset).map_or(current.len(), |o| o.min(current.len()));
        let end = start.saturating_add(len).min(current.len());
        Ok(current.read(start, end))
    }

    fn append(&mut self, data: &[u8]) -> Result<()> {
        let mut inner = self.vfs.state();
        let name = inner.files[&self.id].name.clone();
        SimVfs::begin(&mut inner, "append", &name)?;
        let grow = {
            let f = &inner.files[&self.id];
            match self.write_pos {
                Some(pos) => pos
                    .saturating_add(data.len())
                    .saturating_sub(f.current.len()),
                None => data.len(),
            }
        };
        SimVfs::check_space(&inner, "append", &name, grow)?;
        let p = inner.fail_writes;
        let written = if p > 0.0 && inner.rng.random_bool(p) {
            Some(inner.rng.random_usize_below(data.len() + 1))
        } else {
            None
        };
        let n = written.unwrap_or(data.len());
        *inner.appended.entry(name.clone()).or_default() += n as u64;
        let file = inner.files.get_mut(&self.id).expect("open file exists");
        match written {
            Some(n) => {
                file.write(&mut self.write_pos, &data[..n]);
                Err(Error::Io {
                    op: "append",
                    file: name,
                    message: "injected".to_owned(),
                })
            }
            None => {
                file.write(&mut self.write_pos, data);
                let len = file.current.len();
                inner.holds.len = len;
                Ok(())
            }
        }
    }

    fn sync(&mut self) -> Result<()> {
        self.sync_as("sync")
    }

    fn sync_data(&mut self) -> Result<()> {
        self.sync_as("sync_data")
    }

    fn sync_handle(&self) -> Result<Box<dyn SyncHandle>> {
        let mut inner = self.vfs.state();
        let name = inner.files[&self.id].name.clone();
        SimVfs::begin(&mut inner, "sync_handle", &name)?;
        SimVfs::check_fd_limit(&inner, "sync_handle", &name)?;
        *inner.handles.entry(self.id).or_default() += 1;
        Ok(Box::new(SimSyncHandle(SimFile {
            vfs: self.vfs.clone(),
            id: self.id,
            write_pos: None,
        })))
    }
}

/// A sync handle (rule 10): a [`SimFile`] used only for `sync_data`, so it has the file's crash
/// semantics, keeps the file object alive and releases it when dropped.
struct SimSyncHandle(SimFile);

impl SyncHandle for SimSyncHandle {
    fn sync_data(&self) -> Result<()> {
        sync_file(&self.0.vfs, self.0.id, "sync_data")
    }
}

// A read handle is a `SimFile` that is never appended to; it keeps its file object alive like
// any open handle (rule 7) and reads the current content.
impl VfsReadFile for SimFile {
    fn len(&self) -> Result<u64> {
        VfsFile::len(self)
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        VfsFile::read_at(self, offset, len)
    }

    fn read_all(&self) -> Result<Vec<u8>> {
        VfsFile::read_all(self)
    }

    /// One `read_at` operation (rule 1), copying from the file's current content.
    fn read_into(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let mut inner = self.vfs.state();
        let name = inner.files[&self.id].name.clone();
        SimVfs::begin(&mut inner, "read_at", &name)?;
        let (p, pfx) = (inner.extra.fail_reads, inner.extra.fail_read_prefix.clone());
        SimVfs::check_fault(
            &mut inner.rng,
            p,
            pfx.as_deref(),
            &[&name],
            "read_at",
            &name,
        )?;
        let current = &inner.files[&self.id].current;
        let start = usize::try_from(offset).map_or(current.len(), |o| o.min(current.len()));
        Ok(current.read_into(start, buf))
    }
}

impl SimFile {
    /// `sync` and `sync_data`: the model has no metadata apart from the length (rule 5).
    fn sync_as(&mut self, op: &'static str) -> Result<()> {
        sync_file(&self.vfs, self.id, op)
    }
}

/// Syncs file object `id`: rule 3 on a failure, else its durable content becomes its current
/// content. Reads the file object's current directory name under the mutex so renames
/// (`wal-spare-* -> wal-*.wal`) take effect immediately on open handles (`ADR-0011`).
fn sync_file(vfs: &SimVfs, id: FileId, op: &'static str) -> Result<()> {
    let mut inner = vfs.state();
    let name = inner.files[&id].name.clone();
    SimVfs::begin(&mut inner, op, &name)?;
    let p_survived = inner.extra.fail_syncs_survived;
    let matches_survived = inner
        .extra
        .fail_sync_survived_prefix
        .as_ref()
        .is_some_and(|prefix| name.starts_with(prefix));
    let fail_survived = matches_survived || (p_survived > 0.0 && inner.rng.random_bool(p_survived));
    let p = inner.fail_syncs;
    let matches = inner
        .fail_sync_prefix
        .as_ref()
        .is_some_and(|prefix| name.starts_with(prefix));
    let fail = !fail_survived && (matches || (p > 0.0 && inner.rng.random_bool(p)));
    let file = inner.files.get_mut(&id).expect("open file exists");
    if fail {
        let start = file
            .dirty_from
            .take()
            .unwrap_or_else(|| file.durable.len().min(file.current.len()));
        if start < file.current.len() {
            file.lost.push(start..file.current.len());
        }
        // The lost bytes now count as "durable" zeros for later syncs.
        file.durable = file.persistable();
        return Err(Error::Io {
            op,
            file: name,
            message: "injected".to_owned(),
        });
    }
    let overwritten = file.dirty_from.take().is_some();
    if file.lost.is_empty() && !overwritten && file.durable.len() <= file.current.len() {
        // Append-only without lost bytes: `durable` is a prefix of `current`; share the
        // new pages and copy the tail's new bytes (no whole-file copy, item 2b).
        let FileObj {
            current, durable, ..
        } = file;
        durable.sync_from(current);
    } else {
        file.durable = file.persistable();
    }
    let len = file.current.len();
    inner.holds.len = len;
    if fail_survived {
        return Err(Error::Io {
            op,
            file: name,
            message: "injected (data survived)".to_owned(),
        });
    }
    Ok(())
}

impl Drop for SimFile {
    fn drop(&mut self) {
        let mut inner = self.vfs.state();
        let name = inner
            .files
            .get(&self.id)
            .map_or_else(String::new, |f| f.name.clone());
        inner.holds.label("close", &name);
        if let Some(n) = inner.handles.get_mut(&self.id) {
            *n -= 1;
            if *n == 0 {
                inner.handles.remove(&self.id);
                inner.free_if_unreferenced(self.id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(vfs: &SimVfs, name: &str, data: &[u8], sync: bool) {
        let mut f = vfs.create(name).unwrap();
        f.append(data).unwrap();
        if sync {
            f.sync().unwrap();
        }
    }

    /// Clones share one lock (ADR-0038), a guard's drop releases it, and a
    /// crash returns an unlocked file system while the crashed one stays locked. The lock is
    /// not an operation of the crash model.
    #[test]
    fn lock_is_shared_by_clones_and_cleared_by_a_crash() {
        let vfs = SimVfs::new(1);
        let guard = vfs.lock().unwrap();
        let other = vfs.clone();
        assert!(matches!(other.lock(), Err(Error::DatabaseLocked { .. })));
        assert_eq!(vfs.ops(), 0, "not counted");
        assert!(vfs.list().unwrap().is_empty(), "no file");
        let crashed = vfs.crash(1);
        let crashed_guard = crashed.lock().unwrap();
        assert!(matches!(vfs.lock(), Err(Error::DatabaseLocked { .. })));
        drop(guard);
        let again = other.lock().unwrap();
        assert!(matches!(crashed.lock(), Err(Error::DatabaseLocked { .. })));
        drop((again, crashed_guard));
        vfs.halt_after(0);
        drop(vfs.lock().unwrap());
        assert!(vfs.exists("x").is_err(), "exists is an operation");
    }

    /// `exists` is a lookup of the current name.
    #[test]
    fn exists_sees_current_names() {
        let vfs = SimVfs::new(1);
        assert!(!vfs.exists("a").unwrap());
        write(&vfs, "a", b"1", false);
        assert!(vfs.exists("a").unwrap());
        vfs.remove("a").unwrap();
        assert!(!vfs.exists("a").unwrap());
    }

    /// The bench's counters by suffix: bytes appended, and handles open on current names.
    #[test]
    fn suffix_counters_count_bytes_and_open_handles() {
        let vfs = SimVfs::new(1);
        write(&vfs, "1.run", &[1; 10], true);
        write(&vfs, "2.run", &[2; 5], true);
        write(&vfs, "3.sys", &[3; 7], true);
        assert_eq!(vfs.appended_bytes_ending(".run"), 15);
        assert_eq!(vfs.appended_bytes_ending(".sys"), 7);
        assert_eq!(vfs.open_handles_ending(".run"), 0);
        let a = vfs.open_read("1.run").unwrap();
        let b = vfs.open_read("1.run").unwrap();
        let c = vfs.open_read("3.sys").unwrap();
        assert_eq!(vfs.open_handles_ending(".run"), 2);
        drop((a, b, c));
        assert_eq!(vfs.open_handles_ending(".run"), 0);
    }

    #[test]
    fn removed_files_are_freed_once_unreferenced() {
        let vfs = SimVfs::new(1);
        write(&vfs, "a", &[1; 4096], true);
        write(&vfs, "b", &[2; 10], true);
        vfs.sync_dir().unwrap();
        assert_eq!(vfs.file_objects(), 2);
        let handle = vfs.open("a").unwrap();
        vfs.remove("a").unwrap();
        vfs.sync_dir().unwrap();
        assert_eq!(vfs.file_objects(), 2, "an open handle keeps it");
        assert_eq!(handle.read_all().unwrap().len(), 4096);
        drop(handle);
        assert_eq!(vfs.file_objects(), 1);
        assert_eq!(vfs.resident_bytes(), 20);
        assert_eq!(vfs.durable_bytes(), 10);
        assert!(vfs.heap_bytes() >= 20);
        // A removal not yet durable keeps the object (a crash may restore the entry).
        vfs.remove("b").unwrap();
        assert_eq!(vfs.file_objects(), 1);
        let restored = (0..20).any(|seed| vfs.crash(seed).list().unwrap() == vec!["b"]);
        assert!(restored, "a crash may bring the removed entry back");
        vfs.sync_dir().unwrap();
        assert_eq!(vfs.file_objects(), 0);
        assert_eq!(vfs.appended_bytes(""), 4106);
        assert_eq!(vfs.appended_bytes("a"), 4096);
        write(&vfs, "c", &[3; 7], false);
        assert_eq!(
            vfs.durable_bytes(),
            0,
            "unsynced data and names are not durable"
        );
    }

    /// Rule 10: a sync handle syncs the file object its file names, with the file's own crash
    /// model (unsynced bytes may tear, synced ones survive), and keeps the object alive.
    #[test]
    fn sync_handles_sync_the_same_file_object() {
        let vfs = SimVfs::new(5);
        let mut f = vfs.create("w").unwrap();
        vfs.sync_dir().unwrap();
        let handle = f.sync_handle().unwrap();
        f.append(&[1; 700]).unwrap();
        handle.sync_data().unwrap();
        assert_eq!(vfs.durable_content("w").unwrap(), vec![1; 700]);
        f.append(&[2; 1500]).unwrap();
        let lengths: std::collections::BTreeSet<usize> = (0..40)
            .map(|seed| {
                let c = vfs.crash(seed).open("w").unwrap().read_all().unwrap();
                assert_eq!(c[..700], [1; 700], "synced bytes survive");
                c.len()
            })
            .collect();
        assert!(lengths.len() > 1, "unsynced bytes may tear: {lengths:?}");
        drop(f);
        vfs.remove("w").unwrap();
        vfs.sync_dir().unwrap();
        assert_eq!(vfs.file_objects(), 1, "the handle keeps the object");
        handle.sync_data().unwrap();
        drop(handle);
        assert_eq!(vfs.file_objects(), 0);
        // A failed sync through a handle loses the unsynced bytes, as the file's own would.
        let mut f = vfs.create("x").unwrap();
        let handle = f.sync_handle().unwrap();
        f.append(&[3; 10]).unwrap();
        vfs.fail_syncs(1.0);
        assert!(handle.sync_data().is_err());
        vfs.clear_faults();
        f.sync_data().unwrap();
        assert_eq!(vfs.durable_content("x"), None, "name not durable");
        vfs.sync_dir().unwrap();
        assert_eq!(
            vfs.durable_content("x").unwrap(),
            vec![0; 10],
            "lost bytes are zeros"
        );
    }

    #[test]
    fn measured_holds_name_the_longest_operation() {
        let vfs = SimVfs::new(1);
        write(&vfs, "a", &[1; 10], true);
        assert_eq!(vfs.take_holds(), SimHolds::default(), "off by default");
        let mut f = vfs.create("big.tbl").unwrap();
        vfs.measure_holds(true);
        f.append(&vec![7; 1 << 20]).unwrap();
        let hold = vfs.take_holds().hold;
        assert!(hold.duration > Duration::ZERO);
        assert_eq!(hold.file, "big.tbl", "{hold:?}");
        assert_eq!((hold.op, hold.len), ("append", 1 << 20));
        assert_eq!(vfs.take_holds().hold.duration, Duration::ZERO, "taken");
        vfs.measure_holds(false);
        f.sync().unwrap();
        assert_eq!(vfs.take_holds(), SimHolds::default());

        // Deterministically verify that the longest hold wins regardless of OS scheduling.
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let asked = Arc::new(AtomicBool::new(false));
        let sim = SimVfs::new(1).with_hold_clock(Arc::clone(&clock), asked);
        sim.measure_holds(true);
        {
            let mut h = sim.state();
            h.holds.label("short", "a.tbl");
        }
        {
            let mut h = sim.state();
            h.holds.label("long", "b.tbl");
            h.holds.len = 4096;
            clock.fetch_add(10_000_000, std::sync::atomic::Ordering::AcqRel);
        }
        {
            let mut h = sim.state();
            h.holds.label("trailing", "c.tbl");
        }
        let hold = sim.take_holds().hold;
        assert_eq!(hold.file, "b.tbl", "{hold:?}");
        assert_eq!((hold.op, hold.len), ("long", 4096));
        assert_eq!(hold.duration, Duration::from_millis(11));
    }

    /// Code review of items 2a, 2b and 8 (H1): an operation that waits for the mutex records
    /// the wait apart, and its hold excludes it. A second thread holds the mutex for 200 ms of
    /// simulated time (an unmeasured hold, as `take_holds`' own) while an append waits for it:
    /// the window's longest hold is the append's own 1 ms tick; its wait is the 200 ms. Before
    /// the fix the append's hold included the wait (must fail: checked by hand).
    #[test]
    #[allow(clippy::disallowed_methods)] // real threads synchronized via simulated hold clock (ADR-0011)
    fn a_waiters_hold_excludes_its_wait() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let clock = Arc::new(AtomicU64::new(0));
        let asked = Arc::new(AtomicBool::new(false));
        let vfs = SimVfs::new(1).with_hold_clock(Arc::clone(&clock), Arc::clone(&asked));
        let mut f = vfs.create("wal-1.log").unwrap();
        vfs.measure_holds(true);
        vfs.take_holds();
        clock.store(0, Ordering::Release);
        asked.store(false, Ordering::Release);

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = {
            let vfs = vfs.clone();
            let clock = Arc::clone(&clock);
            let asked = Arc::clone(&asked);
            std::thread::spawn(move || {
                let mut held = vfs.state();
                held.started = None; // not measured: only the waiter's figures are
                asked.store(false, Ordering::Release);
                locked_tx.send(()).unwrap();
                while !asked.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                clock.fetch_add(200_000_000, Ordering::AcqRel);
                drop(held);
            })
        };
        locked_rx.recv().unwrap();
        f.append(&[1; 100]).unwrap();
        holder.join().unwrap();
        let SimHolds { hold, wait } = vfs.take_holds();
        assert_eq!(
            (wait.op, wait.file.as_str(), wait.duration),
            ("append", "wal-1.log", Duration::from_millis(200)),
            "{wait:?}"
        );
        assert_eq!(
            (hold.op, hold.file.as_str(), hold.duration),
            ("append", "wal-1.log", Duration::from_millis(1)),
            "the append's hold excludes its wait: {hold:?}"
        );
    }

    #[test]
    fn incremental_sync_matches_full_sync() {
        // Same appends and syncs, with and without a failed sync in between: the durable
        // content is what a full copy would give.
        let vfs = SimVfs::new(3);
        let mut f = vfs.create("a").unwrap();
        vfs.sync_dir().unwrap();
        for i in 0..20u8 {
            f.append(&[i; 700]).unwrap();
            f.sync().unwrap();
        }
        let expected: Vec<u8> = (0..20u8).flat_map(|i| [i; 700]).collect();
        assert_eq!(vfs.durable_content("a").unwrap(), expected);
        vfs.fail_syncs(1.0);
        f.append(&[99; 100]).unwrap();
        assert!(f.sync().is_err());
        vfs.clear_faults();
        f.append(&[7; 10]).unwrap();
        f.sync().unwrap();
        let mut expected = expected;
        expected.extend([0; 100]);
        expected.extend([7; 10]);
        assert_eq!(
            vfs.durable_content("a").unwrap(),
            expected,
            "lost bytes stay zero"
        );
    }

    #[test]
    fn synced_data_and_entries_survive_every_crash() {
        let vfs = SimVfs::new(1);
        write(&vfs, "a", &[7; 1500], true);
        vfs.sync_dir().unwrap();
        for seed in 0..50 {
            let after = vfs.crash(seed);
            assert_eq!(after.list().unwrap(), vec!["a"]);
            assert_eq!(after.open("a").unwrap().read_all().unwrap(), vec![7; 1500]);
        }
    }

    #[test]
    fn unsynced_appends_may_vanish_or_tear_by_sector() {
        let vfs = SimVfs::new(1);
        let mut f = vfs.create("a").unwrap();
        f.append(&[1; 512]).unwrap();
        f.sync().unwrap();
        vfs.sync_dir().unwrap();
        f.append(&[2; 1024]).unwrap();
        let mut lengths = std::collections::BTreeSet::new();
        for seed in 0..200 {
            let data = vfs.crash(seed).open("a").unwrap().read_all().unwrap();
            assert!(data[..512].iter().all(|b| *b == 1), "synced prefix intact");
            lengths.insert(data.len());
            for sector in data[512..].chunks(SECTOR) {
                assert!(sector.iter().all(|b| *b == 2) || sector.iter().all(|b| *b == 0));
            }
        }
        assert_eq!(lengths, [512, 1024, 1536].into_iter().collect());
    }

    #[test]
    fn unsynced_directory_ops_may_vanish() {
        let vfs = SimVfs::new(1);
        write(&vfs, "a", b"x", true);
        let outcomes: std::collections::BTreeSet<Vec<String>> =
            (0..100).map(|s| vfs.crash(s).list().unwrap()).collect();
        assert_eq!(
            outcomes,
            [vec![], vec!["a".to_owned()]].into_iter().collect()
        );
    }

    #[test]
    fn rename_without_sync_dir_may_revert_and_keeps_old_content_reachable() {
        let vfs = SimVfs::new(1);
        write(&vfs, "a", b"old", true);
        write(&vfs, "b.tmp", b"new", true);
        vfs.sync_dir().unwrap();
        vfs.rename("b.tmp", "a").unwrap();
        let mut seen = std::collections::BTreeSet::new();
        for seed in 0..100 {
            let after = vfs.crash(seed);
            seen.insert(after.open("a").unwrap().read_all().unwrap());
        }
        assert_eq!(
            seen,
            [b"new".to_vec(), b"old".to_vec()].into_iter().collect()
        );
    }

    #[test]
    fn failed_sync_makes_bytes_lost_but_readable() {
        let vfs = SimVfs::new(3);
        let mut f = vfs.create("a").unwrap();
        vfs.sync_dir().unwrap();
        f.append(b"lost").unwrap();
        vfs.fail_syncs(1.0);
        assert!(f.sync().is_err());
        vfs.fail_syncs(0.0);
        assert_eq!(f.read_all().unwrap(), b"lost", "still readable");
        f.append(b"kept").unwrap();
        f.sync().unwrap();
        for seed in 0..50 {
            let data = vfs.crash(seed).open("a").unwrap().read_all().unwrap();
            assert_eq!(
                data, b"\0\0\0\0kept",
                "lost bytes zero in place, later bytes do not move"
            );
        }
    }

    #[test]
    fn failed_sync_dir_keeps_entries_pending() {
        let vfs = SimVfs::new(5);
        write(&vfs, "a", b"x", true);
        vfs.fail_syncs(1.0);
        assert!(vfs.sync_dir().is_err());
        vfs.fail_syncs(0.0);
        assert!(vfs.durable_content("a").is_none());
        vfs.sync_dir().unwrap();
        assert_eq!(vfs.durable_content("a").unwrap(), b"x");
    }

    #[test]
    fn failed_append_writes_a_prefix() {
        let vfs = SimVfs::new(9);
        let mut f = vfs.create("a").unwrap();
        vfs.fail_writes(1.0);
        assert!(f.append(&[1; 100]).is_err());
        let len = f.read_all().unwrap().len();
        assert!(len <= 100);
    }

    #[test]
    fn create_over_durable_name_makes_a_new_file() {
        let vfs = SimVfs::new(2);
        write(&vfs, "a", b"first", true);
        vfs.sync_dir().unwrap();
        vfs.remove("a").unwrap();
        write(&vfs, "a", b"second", true);
        let seen: std::collections::BTreeSet<Option<Vec<u8>>> = (0..100)
            .map(|s| vfs.crash(s).open("a").ok().map(|f| f.read_all().unwrap()))
            .collect();
        assert!(seen.contains(&Some(b"first".to_vec())));
        assert!(seen.contains(&Some(b"second".to_vec())));
        assert!(seen.iter().all(|c| c.is_none()
            || c == &Some(b"first".to_vec())
            || c == &Some(b"second".to_vec())));
    }

    #[test]
    fn halt_stops_every_later_call() {
        let vfs = SimVfs::new(1);
        let mut f = vfs.create("a").unwrap();
        vfs.halt_after(1);
        f.append(b"ok").unwrap();
        assert!(vfs.halted());
        assert!(matches!(f.sync(), Err(Error::Io { message, .. }) if message == "halted"));
        assert!(vfs.list().is_err());
        assert_eq!(vfs.ops(), 4);
    }

    #[test]
    fn crash_result_is_fully_durable() {
        let vfs = SimVfs::new(1);
        write(&vfs, "a", &[3; 700], false);
        let after = vfs.crash(4);
        let again: Vec<_> = (0..20).map(|s| after.crash(s).list().unwrap()).collect();
        assert!(again.windows(2).all(|w| w[0] == w[1]));
        if let Ok(f) = after.open("a") {
            let data = f.read_all().unwrap();
            assert!((0..20).all(|s| after.crash(s).open("a").unwrap().read_all().unwrap() == data));
        }
    }

    #[test]
    fn crash_mixes_sectors_leaving_holes_before_data() {
        let vfs = SimVfs::new(1);
        let mut f = vfs.create("a").unwrap();
        vfs.sync_dir().unwrap();
        f.append(&[2; 2048]).unwrap();
        let hole_then_data = (0..200).any(|seed| {
            let data = vfs.crash(seed).open("a").unwrap().read_all().unwrap();
            let sectors: Vec<bool> = data
                .chunks(SECTOR)
                .map(|c| c.iter().all(|b| *b == 2))
                .collect();
            sectors.windows(2).any(|w| !w[0] && w[1])
        });
        assert!(
            hole_then_data,
            "per-sector mixing produces a zero sector before a data sector"
        );
    }

    #[test]
    fn failed_append_writes_a_strict_prefix_for_some_seed() {
        let lengths: std::collections::BTreeSet<usize> = (0..50)
            .map(|seed| {
                let vfs = SimVfs::new(seed);
                let mut f = vfs.create("a").unwrap();
                vfs.fail_writes(1.0);
                assert!(f.append(&[1; 100]).is_err());
                f.read_all().unwrap().len()
            })
            .collect();
        assert!(lengths.iter().all(|n| *n <= 100));
        assert!(lengths.iter().any(|n| (1..100).contains(n)), "{lengths:?}");
    }

    #[test]
    fn rename_moves_only_the_renamed_file_object() {
        let vfs = SimVfs::new(1);
        write(&vfs, "x.tmp", b"A", true);
        vfs.sync_dir().unwrap();
        vfs.remove("x.tmp").unwrap();
        write(&vfs, "x.tmp", b"B", true);
        vfs.rename("x.tmp", "x").unwrap();
        for seed in 0..100 {
            let after = vfs.crash(seed);
            if let Ok(f) = after.open("x") {
                assert_eq!(
                    f.read_all().unwrap(),
                    b"B",
                    "x only ever names the renamed object"
                );
            }
        }
    }

    #[test]
    fn reads_count_as_operations_and_halt_has_no_side_effects() {
        let vfs = SimVfs::new(1);
        let mut f = vfs.create("a").unwrap();
        let before = vfs.ops();
        f.read_all().unwrap();
        f.len().unwrap();
        assert_eq!(vfs.ops(), before + 2);
        vfs.halt_after(0);
        assert!(f.append(b"x").is_err());
        vfs.halt_after(1);
        assert!(
            f.read_all().unwrap().is_empty(),
            "halted append wrote nothing"
        );
    }

    #[test]
    fn sync_data_is_sync_in_the_crash_model() {
        let vfs = SimVfs::new(1);
        let mut f = vfs.create("a").unwrap();
        vfs.sync_dir().unwrap();
        f.append(&[1; 1500]).unwrap();
        f.sync_data().unwrap();
        for seed in 0..50 {
            let data = vfs.crash(seed).open("a").unwrap().read_all().unwrap();
            assert_eq!(data, vec![1; 1500], "data synced with sync_data survives");
        }
        // A failed sync_data makes the bytes lost, like a failed sync.
        f.append(b"lost").unwrap();
        vfs.fail_syncs(1.0);
        assert!(matches!(
            f.sync_data(),
            Err(Error::Io {
                op: "sync_data",
                ..
            })
        ));
        vfs.clear_faults();
        f.append(b"kept").unwrap();
        f.sync_data().unwrap();
        let mut expected = vec![1; 1500];
        expected.extend_from_slice(b"\0\0\0\0kept");
        assert_eq!(vfs.durable_content("a").unwrap(), expected);
        vfs.fail_syncs_matching("a");
        assert!(f.sync_data().is_err());
        vfs.clear_faults();
        vfs.halt_after(0);
        assert!(matches!(f.sync_data(), Err(Error::Io { message, .. }) if message == "halted"));
    }

    #[test]
    fn read_at_is_an_operation_and_sees_lost_bytes() {
        let vfs = SimVfs::new(1);
        let mut f = vfs.create("a").unwrap();
        f.append(b"abcdef").unwrap();
        vfs.fail_syncs(1.0);
        assert!(f.sync().is_err());
        vfs.clear_faults();
        let before = vfs.ops();
        assert_eq!(f.read_at(2, 3).unwrap(), b"cde", "lost bytes stay readable");
        assert_eq!(vfs.ops(), before + 1);
        vfs.halt_after(0);
        assert!(f.read_at(0, 1).is_err());
    }

    #[test]
    fn random_stream_is_seeded_and_separate_from_faults() {
        let draws = |vfs: &SimVfs| (0..4).map(|_| vfs.random_u64()).collect::<Vec<_>>();
        assert_eq!(draws(&SimVfs::new(7)), draws(&SimVfs::new(7)));
        assert_ne!(draws(&SimVfs::new(7)), draws(&SimVfs::new(8)));
        // Drawing random bits neither counts as an operation nor shifts fault decisions.
        let outcomes = |draw: bool| {
            let vfs = SimVfs::new(3);
            let mut f = vfs.create("a").unwrap();
            vfs.fail_syncs(0.5);
            let ops = vfs.ops();
            (0..32)
                .map(|_| {
                    if draw {
                        vfs.random_u64();
                    }
                    f.sync().is_ok()
                })
                .chain([vfs.ops() - ops == 32])
                .collect::<Vec<_>>()
        };
        assert_eq!(outcomes(false), outcomes(true));
        // After a crash the stream is re-derived from the crash seed.
        let vfs = SimVfs::new(7);
        vfs.random_u64();
        assert_eq!(draws(&vfs.crash(5)), draws(&SimVfs::new(9).crash(5)));
        assert_ne!(draws(&vfs.crash(5)), draws(&vfs.crash(6)));
    }

    #[test]
    fn same_seed_same_crash() {
        let vfs = SimVfs::new(1);
        let mut f = vfs.create("a").unwrap();
        f.append(&[5; 3000]).unwrap();
        let a: Vec<_> = (0..10)
            .map(|s| vfs.crash(s).open("a").map(|f| f.read_all().unwrap()).ok())
            .collect();
        let b: Vec<_> = (0..10)
            .map(|s| vfs.crash(s).open("a").map(|f| f.read_all().unwrap()).ok())
            .collect();
        assert_eq!(a, b);
    }

    #[test]
    fn rename_updates_open_handle_name_for_wal_spare_rollover() {
        let vfs = SimVfs::new(19);
        let mut spare = vfs.create("wal-spare-00000000000000000000.spare").unwrap();
        let syncer = spare.sync_handle().unwrap();
        vfs.rename(
            "wal-spare-00000000000000000000.spare",
            "wal-00000000000000000002.wal",
        )
        .unwrap();
        spare.append(b"header+frame").unwrap();
        assert_eq!(
            vfs.appended_bytes_ending(".wal"),
            12,
            "post-rename appends are attributed to the .wal segment"
        );
        // Faulting `wal-spare-` no longer hits the renamed WAL segment.
        vfs.fail_syncs_matching("wal-spare-");
        syncer.sync_data().unwrap();
        // Faulting active `wal-0` segments hits the spare-rolled open handle and sync_handle.
        vfs.fail_syncs_matching("wal-0");
        spare.append(b"more").unwrap();
        let err = syncer.sync_data().unwrap_err();
        assert!(
            matches!(err, Error::Io { file, .. } if file == "wal-00000000000000000002.wal"),
            "expected post-rename WAL filename in sync error"
        );
        vfs.clear_faults();
        vfs.fail_reads_matching("wal-0");
        assert!(spare.read_at(0, 4).is_err());
    }

    #[test]
    fn persistent_enospc_and_max_bytes_reject_growth_without_corrupting_durable_data() {
        let vfs = SimVfs::new(23);
        let mut f = vfs.create("a.wal").unwrap();
        f.append(b"durable").unwrap();
        f.sync().unwrap();
        vfs.sync_dir().unwrap();

        vfs.set_enospc(true);
        assert!(vfs.create("b.wal").is_err());
        assert!(vfs.create_preallocated("c.wal", 64).is_err());
        assert!(f.append(b"blocked").is_err());
        assert_eq!(f.read_all().unwrap(), b"durable", "ENOSPC writes 0 bytes");
        assert_eq!(
            vfs.crash(1).open("a.wal").unwrap().read_all().unwrap(),
            b"durable"
        );

        vfs.set_enospc(false);
        vfs.set_max_bytes(Some(10));
        assert!(f.append(b"1234").is_err(), "7 + 4 > 10 quota");
        assert!(vfs.create_preallocated("p.spare", 8).is_err());
        assert!(
            !vfs.exists("p.spare").unwrap(),
            "failed preallocate cleaned up"
        );
        f.append(b"123").unwrap();
        assert_eq!(f.len().unwrap(), 10);
        vfs.clear_faults();
        f.append(b"!").unwrap();
        assert_eq!(f.len().unwrap(), 11);
    }

    #[test]
    fn synced_bit_rot_and_create_rename_read_open_faults() {
        let vfs = SimVfs::new(31);
        write(&vfs, "seg.run", &[0xAA; 64], true);
        vfs.sync_dir().unwrap();

        assert!(vfs.corrupt_synced_bit("seg.run", 10, 0));
        let crashed = vfs.crash(0);
        let bytes = crashed.open_read("seg.run").unwrap().read_all().unwrap();
        assert_eq!(bytes[10], 0xAB);
        assert_eq!(bytes[9], 0xAA);

        let (off, bit) = vfs.corrupt_random_synced_bit("seg.run", 20..40).unwrap();
        assert!((20..40).contains(&off) && bit < 8);
        assert_ne!(vfs.durable_content("seg.run").unwrap()[off], 0xAA);

        vfs.fail_creates_matching("tmp-");
        assert!(vfs.create("tmp-1").is_err());
        assert!(vfs.create("ok-1").is_ok());

        vfs.fail_renames_matching("seg.");
        assert!(vfs.rename("seg.run", "seg2.run").is_err());

        vfs.fail_opens_matching("seg.");
        assert!(vfs.open("seg.run").is_err());
        assert!(vfs.open_read("seg.run").is_err());

        vfs.clear_faults();
        let r = vfs.open_read("seg.run").unwrap();
        vfs.fail_reads(1.0);
        assert!(r.read_at(0, 8).is_err());
        let mut buf = [0u8; 8];
        assert!(r.read_into(0, &mut buf).is_err());
        vfs.clear_faults();
        assert_eq!(r.read_at(0, 4).unwrap(), vec![0xAA; 4]);
    }

    #[test]
    fn halt_on_next_triggers_independent_of_prior_ops() {
        let vfs = SimVfs::new(42);
        let mut wal = vfs.create("wal-0001.wal").unwrap();
        let mut run = vfs.create("000001.run").unwrap();
        vfs.halt_on_next("sync_data", "wal-");
        assert!(!vfs.halted());
        run.append(b"run-data").unwrap();
        run.sync_data().unwrap();
        wal.append(b"frame-bytes").unwrap();
        assert!(!vfs.halted(), "non-matching ops and prefixes do not halt");
        let err = wal.sync_data().unwrap_err();
        assert!(vfs.halted());
        assert!(format!("{err}").contains("halted"));
        assert!(run.append(b"after-halt").is_err());
    }

    #[test]
    fn sync_failed_data_survived_persists_bytes_across_crash() {
        let vfs = SimVfs::new(43);
        let mut f = vfs.create("MANIFEST-0001").unwrap();
        f.append(b"header").unwrap();
        f.sync_data().unwrap();
        vfs.sync_dir().unwrap();

        vfs.fail_syncs_survived_matching("MANIFEST-");
        f.append(b"-survived-frame").unwrap();
        let err = f.sync_data().unwrap_err();
        assert!(matches!(err, Error::Io { .. }));
        drop(f);

        let crashed = vfs.crash(1);
        let got = crashed
            .open_read("MANIFEST-0001")
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(got, b"header-survived-frame");

        // Also verify sync_dir survived failure persists pending creates.
        vfs.clear_faults();
        let mut g = vfs.create("other.dat").unwrap();
        g.append(b"ok").unwrap();
        g.sync().unwrap();
        vfs.fail_syncs_survived(1.0);
        assert!(vfs.sync_dir().is_err());
        let crashed2 = vfs.crash(2);
        assert!(crashed2.exists("other.dat").unwrap());
    }

    #[test]
    fn crash_modes_model_kill9_drop_unsynced_and_torn_prefix() {
        let vfs = SimVfs::new(99);
        let mut f = vfs.create("wal.log").unwrap();
        let synced = vec![0xAA; 256];
        f.append(&synced).unwrap();
        f.sync_data().unwrap();
        vfs.sync_dir().unwrap();

        let unsynced = vec![0xBB; 2048];
        f.append(&unsynced).unwrap();
        drop(f);
        let mut pending_file = vfs.create("unsynced.tmp").unwrap();
        pending_file.append(b"page-cache-only").unwrap();
        drop(pending_file);

        // Kill9 preserves all page-cache writes and pending directory entries intact.
        let kill9 = vfs.crash_with(1, CrashMode::Kill9);
        assert!(kill9.exists("unsynced.tmp").unwrap());
        let got_kill9 = kill9.open_read("wal.log").unwrap().read_all().unwrap();
        assert_eq!(got_kill9.len(), synced.len() + unsynced.len());
        assert_eq!(&got_kill9[..synced.len()], synced.as_slice());
        assert_eq!(&got_kill9[synced.len()..], unsynced.as_slice());

        // PowerLossDropUnsynced reverts every file and directory entry to last synced state.
        let dropped = vfs.crash_with(1, CrashMode::PowerLossDropUnsynced);
        assert!(!dropped.exists("unsynced.tmp").unwrap());
        let got_dropped = dropped.open_read("wal.log").unwrap().read_all().unwrap();
        assert_eq!(got_dropped, synced);

        // PowerLossTornPrefix produces only contiguous prefixes of `synced || unsynced`.
        let mut full = synced.clone();
        full.extend_from_slice(&unsynced);
        for seed in 0..32u64 {
            let torn = vfs.crash_with(seed, CrashMode::PowerLossTornPrefix);
            let got = torn.open_read("wal.log").unwrap().read_all().unwrap();
            assert!(got.len() >= synced.len() && got.len() <= full.len());
            assert_eq!(got.as_slice(), &full[..got.len()]);
        }
    }
}
