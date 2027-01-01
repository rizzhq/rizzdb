//! WAL writer, group-commit sync points, adaptive segment rollover, and background spare maker.

use std::sync::{Arc, PoisonError};
use std::time::Duration;

use rizzdb_core::{Error, Result, Timestamp, TxnId};

use crate::codec::{
    encode_catalog_and_commit, encode_catalog_and_txn_commit, encode_record, encode_txn_abort,
    encode_txn_chunk, encode_txn_commit,
};
#[cfg(feature = "testing")]
use crate::probe::{Phase, PhaseProbe, mark};
use crate::record::{
    CatalogRecord, CommitRecord, Record, TxnAbortRecord, TxnChunkRecord, TxnCommitRecord,
};
use crate::sync::{AtomicBool, AtomicU64, Mutex, Ordering};
use crate::vfs::{SyncHandle, Vfs, VfsFile};

use super::segment::{SegmentClass, SegmentList, classify, list_segments, segment_name};
use super::{FRAME_HEADER, HEADER_LEN, MAX_CHUNK, MAX_RECORD, SegmentHeader};

/// Sub-buckets per power of two of [`SyncStats`]'s histogram.
const SYNC_SUB: usize = 16;
/// Powers of two of [`SyncStats`]'s histogram (nanoseconds up to about 69 s).
const SYNC_OCTAVES: usize = 36;

/// Durations of the WAL's `sync_data` calls:
/// count, total and a log2 histogram in nanoseconds with 16 linear sub-buckets per power of
/// two (quantiles within about 4 %). Measurement only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncStats {
    /// Number of syncs.
    pub count: u64,
    /// Sum of their durations.
    pub total: Duration,
    /// Longest sync.
    pub max: Duration,
    histogram: Vec<u64>,
}

impl Default for SyncStats {
    fn default() -> Self {
        Self {
            count: 0,
            total: Duration::ZERO,
            max: Duration::ZERO,
            histogram: vec![0; SYNC_OCTAVES * SYNC_SUB],
        }
    }
}

impl SyncStats {
    fn bucket(ns: u64) -> usize {
        if ns < SYNC_SUB as u64 {
            return ns as usize;
        }
        let octave = 63 - ns.leading_zeros() as usize; // ns >= 2^octave
        let sub = ((ns >> (octave - 4)) & (SYNC_SUB as u64 - 1)) as usize;
        ((octave - 3) * SYNC_SUB + sub).min(SYNC_OCTAVES * SYNC_SUB - 1)
    }

    /// The midpoint of a bucket in nanoseconds.
    fn midpoint(bucket: usize) -> u64 {
        if bucket < SYNC_SUB {
            return bucket as u64;
        }
        let octave = bucket / SYNC_SUB + 3;
        let sub = (bucket % SYNC_SUB) as u64;
        let width = 1u64 << (octave - 4);
        (1u64 << octave) + sub * width + width / 2
    }

    /// Records one sync.
    pub fn record(&mut self, d: Duration) {
        let ns = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        self.count += 1;
        self.total += d;
        self.max = self.max.max(d);
        self.histogram[Self::bucket(ns)] += 1;
    }

    /// Mean sync duration (zero without syncs).
    pub fn mean(&self) -> Duration {
        self.total
            .checked_div(u32::try_from(self.count).unwrap_or(u32::MAX))
            .unwrap_or_default()
    }

    /// Quantile `q` (0..=1) of the sync durations (bucket midpoint; zero without syncs).
    pub fn quantile(&self, q: f64) -> Duration {
        if self.count == 0 {
            return Duration::ZERO;
        }
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let rank = ((self.count as f64 * q.clamp(0.0, 1.0)).ceil() as u64).max(1);
        let mut seen = 0;
        for (i, n) in self.histogram.iter().enumerate() {
            seen += n;
            if seen >= rank {
                return Duration::from_nanos(Self::midpoint(i)).min(self.max);
            }
        }
        self.max
    }

    /// The syncs recorded since `earlier` (a snapshot of the same writer); `max` is kept.
    pub fn since(&self, earlier: &SyncStats) -> SyncStats {
        SyncStats {
            count: self.count - earlier.count,
            total: self.total.saturating_sub(earlier.total),
            max: self.max,
            histogram: self
                .histogram
                .iter()
                .zip(&earlier.histogram)
                .map(|(a, b)| a - b)
                .collect(),
        }
    }
}

/// What a writer shares with its sync points (ADR-0023 decision 2.3): the permanent failure
/// flag, the synced-through timestamp and the sync statistics.
#[derive(Debug)]
pub(super) struct WalShared {
    /// Set by any failed write or sync: every later append, sync point and sync fails with
    /// `CommitOutcomeUnknown`, and `durable` never rises again (a later `fsync` may succeed
    /// after the kernel dropped dirty pages).
    failed: AtomicBool,
    /// Every frame at or below it is durable: raised by successful syncs (`fetch_max`); written
    /// into every frame as `synced_through`.
    pub(super) durable: AtomicU64,
    /// Durations of every `sync_data` (writer and sync points); a leaf mutex.
    stats: Mutex<SyncStats>,
    /// Serializes every `sync_data` of the WAL with the failure flag's update: the handles
    /// share one open file description, and a concurrent
    /// `fdatasync` may return success after another one consumed the error (`errseq`). Held
    /// across the `sync_data`, the failure check and the `durable` raise; a leaf of the log
    /// crate (nothing is locked under it but `stats`). A drainer or a rollover holding the
    /// commit section may wait here for at most one in-progress sync (no wait cycle: the
    /// holder takes no other lock).
    sync_lock: Mutex<()>,
    /// The spare segment ready for the next rollover ([`SpareMaker`]); a leaf.
    pub(super) spare: Mutex<Option<Spare>>,
    /// Names of this writer's spares.
    spare_seq: AtomicU64,
    /// Rollovers that used a spare.
    spares_used: AtomicU64,
    /// The database's segments, for cleanup without listing.
    segments: SegmentList,
    /// Consecutive failed spare creations.
    spare_failures: AtomicU64,
    /// Calls of `SpareMaker::make` to skip before the next attempt (backoff).
    spare_skip: AtomicU64,
    /// Target size (bytes) for the next preallocated segment / spare, doubling on rollover up
    /// to `WalWriter::segment_size`.
    pub(super) next_segment_size: AtomicU64,
}

impl Default for WalShared {
    fn default() -> Self {
        Self {
            failed: AtomicBool::new(false),
            durable: AtomicU64::new(0),
            stats: Mutex::new(SyncStats::default()),
            sync_lock: Mutex::new(()),
            spare: Mutex::new(None),
            spare_seq: AtomicU64::new(0),
            spares_used: AtomicU64::new(0),
            segments: SegmentList::default(),
            spare_failures: AtomicU64::new(0),
            spare_skip: AtomicU64::new(0),
            next_segment_size: AtomicU64::new(0),
        }
    }
}

impl WalShared {
    pub(super) fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    fn fail(&self) {
        self.failed.store(true, Ordering::Release);
    }

    fn record(&self, d: Duration) {
        self.stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record(d);
    }

    /// Syncs `file` and raises `durable` to `through` (unless a failure happened before).
    /// Serialized by `sync_lock`: a sync never overlaps another, and a failure is recorded
    /// (`fail`) before the lock is released and before any bookkeeping, so no later sync can
    /// raise `durable` (decision 2.3). A sync already covered when the lock is acquired is
    /// skipped.
    fn sync(&self, file: &dyn SyncHandle, through: Timestamp) -> Result<Duration> {
        self.sync_inner(file, through, false)
    }

    /// Syncs `file` unconditionally (even when `durable >= through`), required before rolling over
    /// a segment that received untracked frames (`KIND_TXN_CHUNK` / `KIND_TXN_ABORT`, ADR-0081)
    /// after `appended_through` was already synced.
    fn sync_force(&self, file: &dyn SyncHandle, through: Timestamp) -> Result<Duration> {
        self.sync_inner(file, through, true)
    }

    fn sync_inner(
        &self,
        file: &dyn SyncHandle,
        through: Timestamp,
        force: bool,
    ) -> Result<Duration> {
        let _serial = self
            .sync_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.failed() {
            return Err(Error::CommitOutcomeUnknown);
        }
        if !force && self.durable.load(Ordering::Acquire) >= through.get() {
            return Ok(Duration::ZERO);
        }
        #[allow(clippy::disallowed_methods)] // WAL sync timing only
        let started = std::time::Instant::now();
        let synced = file.sync_data();
        if synced.is_err() {
            self.fail();
            return Err(Error::CommitOutcomeUnknown);
        }
        // The synced-through timestamp rises before any bookkeeping, so frames appended from
        // now on carry it (finding 1b).
        self.durable.fetch_max(through.get(), Ordering::AcqRel);
        let took = started.elapsed();
        self.record(took);
        Ok(took)
    }
}

/// A sync point (`WalWriter::sync_point`): the appended-through timestamp and a
/// handle syncing the segment holding it. Earlier segments were synced at their rollover, so a
/// successful [`SyncPoint::sync`] makes every frame up to [`SyncPoint::through`] durable. Cheap
/// to clone; usable from any thread with no lock held.
#[derive(Clone)]
pub struct SyncPoint {
    pub(super) through: Timestamp,
    pub(super) file: Arc<dyn SyncHandle>,
    pub(super) shared: Arc<WalShared>,
}

impl std::fmt::Debug for SyncPoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncPoint")
            .field("through", &self.through)
            .finish_non_exhaustive()
    }
}

impl SyncPoint {
    /// The highest timestamp appended when the point was taken.
    pub fn through(&self) -> Timestamp {
        self.through
    }

    /// Makes every frame up to [`SyncPoint::through`] durable (`sync_data` of the segment,
    /// skipped when the WAL is already synced through it) and returns `through`.
    ///
    /// # Errors
    ///
    /// `CommitOutcomeUnknown` if the sync failed or the WAL failed earlier (or concurrently):
    /// the WAL is then permanently failed, and no later sync raises its durable timestamp.
    pub fn sync(&self) -> Result<Timestamp> {
        if self.shared.failed() {
            return Err(Error::CommitOutcomeUnknown);
        }
        if self.shared.durable.load(Ordering::Acquire) >= self.through.get() {
            return Ok(self.through);
        }
        self.shared.sync(self.file.as_ref(), self.through)?;
        Ok(self.through)
    }
}

/// Starting segment size for adaptive WAL preallocation (1 MiB). When `preallocate` is enabled
/// and the configured `segment_size` exceeds this floor, the initial segment and first spare
/// start at `1 MiB` and subsequent rollovers double monotonically (`1 → 1 → 2 → 4 → 8 → ... →
/// segment_size`), keeping small databases at `≤ 2 MiB` WAL while sustained writers ramp smoothly
/// to full `segment_size`.
pub(super) const ADAPTIVE_MIN_SEGMENT_SIZE: u64 = 1024 * 1024;

/// Appends records to segments this writer created (ADR-0002; group commit, ADR-0023: frames are
/// appended unsynced and synced through [`SyncPoint`]s).
pub struct WalWriter {
    vfs: Arc<dyn Vfs>,
    /// Maximum configured segment size.
    segment_size: u64,
    /// Size of the currently open segment (`<= segment_size`); equals the preallocated file length
    /// when `preallocate` is enabled so `sync_data` never records a size change before rollover.
    pub(super) current_segment_size: u64,
    file: Box<dyn VfsFile>,
    /// The current segment's sync handle.
    handle: Arc<dyn SyncHandle>,
    header: SegmentHeader,
    len: u64,
    frames: u64,
    /// The highest timestamp appended (the timestamp before the first segment's at create).
    appended_through: Timestamp,
    /// Whether the current segment holds untracked frames (`KIND_TXN_CHUNK` / `KIND_TXN_ABORT`,
    /// ADR-0081) that did not advance `appended_through` and must still be synced before rollover.
    untracked_dirty: bool,
    /// Whether newly created segments are preallocated to their target size.
    preallocate: bool,
    #[cfg(feature = "testing")]
    probe: Option<PhaseProbe>,
    pub(super) shared: Arc<WalShared>,
    /// Encoded frame bytes appended since this writer was created (used by the checkpoint
    /// task's WAL-volume rule); shared so it can be read without the commit section.
    appended: Arc<std::sync::atomic::AtomicU64>,
    /// The last successful append's rollover and its sync of the old segment (the
    /// commit-section anatomy splits the WAL write into append and sync without another
    /// clock read).
    last: LastWrite,
}

/// What the last successful append did (measurement only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LastWrite {
    /// Duration of its `sync_data` calls in the appending thread: [`WalWriter::append`]'s
    /// sync, and a rollover's sync of the old segment ([`WalWriter::append_unsynced`]).
    pub sync: Duration,
    /// Whether it created a new segment first (rollover: old segment sync, create, header
    /// sync, directory sync).
    pub rollover: bool,
}

impl WalWriter {
    /// Creates segment `first_commit_ts` (header synced, directory synced) and writes to it.
    /// Its salt differs from the salt of the newest earlier segment with a valid header. Every
    /// record before `first_commit_ts` counts as durable (recovery replayed it from durable
    /// files).
    pub fn create(
        vfs: Arc<dyn Vfs>,
        first_commit_ts: Timestamp,
        segment_size: u64,
    ) -> Result<Self> {
        Self::create_with(vfs, first_commit_ts, segment_size, false)
    }

    /// [`WalWriter::create`]; with `preallocate` every segment it creates is
    /// first written zero-filled to its target size ([`Vfs::create_preallocated`]) and synced
    /// with its header, so a commit's `sync_data` does not record a size change. When
    /// `segment_size` exceeds 1 MiB, preallocation starts at 1 MiB and doubles on each rollover
    /// up to `segment_size`. The reader treats the zero tail as the end of the log.
    pub fn create_with(
        vfs: Arc<dyn Vfs>,
        first_commit_ts: Timestamp,
        segment_size: u64,
        preallocate: bool,
    ) -> Result<Self> {
        Self::create_with_initial_preallocate(
            vfs,
            first_commit_ts,
            segment_size,
            preallocate,
            preallocate,
        )
    }

    pub(crate) fn create_with_initial_preallocate(
        vfs: Arc<dyn Vfs>,
        first_commit_ts: Timestamp,
        segment_size: u64,
        preallocate_initial: bool,
        preallocate_future: bool,
    ) -> Result<Self> {
        let initial_size = if preallocate_future {
            segment_size.min(ADAPTIVE_MIN_SEGMENT_SIZE)
        } else {
            segment_size
        };
        let prealloc_len = preallocate_initial.then_some(initial_size);
        // Leftover spares of an earlier writer are never log data; a name of another shape
        // is not the engine's and stays.
        let spares: Vec<String> = vfs
            .list()?
            .into_iter()
            .filter(|n| is_spare_name(n))
            .collect();
        // Tolerantly: a junk spare never fails open or recovery (finding 4).
        for name in &spares {
            let _ = vfs.remove(name);
        }
        if !spares.is_empty() {
            let _ = vfs.sync_dir();
        }
        let previous = previous_salt(vfs.as_ref(), first_commit_ts)?;
        let (file, header) = new_segment(vfs.as_ref(), first_commit_ts, previous, prealloc_len)?;
        let handle: Arc<dyn SyncHandle> = file.sync_handle()?.into();
        let before = Timestamp::new(first_commit_ts.get().saturating_sub(1));
        let shared = Arc::new(WalShared {
            segments: SegmentList::new(list_segments(vfs.as_ref())?),
            next_segment_size: AtomicU64::new(initial_size),
            ..WalShared::default()
        });
        shared.durable.store(before.get(), Ordering::Release);
        Ok(Self {
            vfs,
            segment_size,
            current_segment_size: initial_size,
            file,
            handle,
            header,
            len: HEADER_LEN as u64,
            frames: 0,
            appended_through: before,
            untracked_dirty: false,
            preallocate: preallocate_future,
            #[cfg(feature = "testing")]
            probe: None,
            shared,
            appended: Arc::default(),
            last: LastWrite::default(),
        })
    }

    /// The database's segments in memory: seeded by this writer's listing at
    /// create, appended at each rollover; [`crate::Checkpointer::set_segments`] hands it to
    /// cleanup.
    pub fn segment_list(&self) -> SegmentList {
        self.shared.segments.clone()
    }

    /// Encoded frame bytes appended so far (headers of new segments not counted).
    pub fn appended_bytes(&self) -> u64 {
        self.appended.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The shared counter behind [`WalWriter::appended_bytes`] (read without the writer).
    pub fn appended_counter(&self) -> Arc<std::sync::atomic::AtomicU64> {
        self.appended.clone()
    }

    /// Replaces the phase probe.
    #[cfg(feature = "testing")]
    #[must_use]
    pub fn with_probe(mut self, probe: Option<PhaseProbe>) -> Self {
        self.probe = probe;
        self
    }

    /// Records `phase` in the phase probe, if one is set (with the `testing` feature).
    #[cfg(feature = "testing")]
    fn mark(&self, phase: Phase) {
        mark(self.probe.as_ref(), phase);
    }

    /// Whether an earlier failure (a write, or a sync through any sync point) permanently
    /// failed the writer.
    pub fn poisoned(&self) -> bool {
        self.shared.failed()
    }

    /// Durations of this writer's `sync_data` calls, its sync points' included (measurement).
    pub fn sync_stats(&self) -> SyncStats {
        self.shared
            .stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The last successful append's sync duration and rollover (measurement).
    pub fn last_write(&self) -> LastWrite {
        self.last
    }

    /// The highest timestamp appended.
    pub fn appended_through(&self) -> Timestamp {
        self.appended_through
    }

    /// Every frame at or below it is durable (monotonic; frozen after a failure).
    pub fn synced_through(&self) -> Timestamp {
        Timestamp::new(self.shared.durable.load(Ordering::Acquire))
    }

    /// Ends the current segment cleanly: if it holds
    /// frames, syncs it and starts a new, empty segment at `appended_through + 1`. A segment
    /// that is not the last one admits no tear, so the final group's frames — protected by no
    /// later frame's `synced_through` — can no longer pass as a torn group. For a clean close;
    /// recovery replaces the empty segment with its fresh one.
    ///
    /// # Errors
    ///
    /// `Poisoned` after an earlier failure; `CommitOutcomeUnknown` if the sync or the new
    /// segment fails (the writer is then permanently failed).
    pub fn seal(&mut self) -> Result<()> {
        if self.shared.failed() {
            return Err(Error::Poisoned);
        }
        if self.frames == 0 {
            return Ok(());
        }
        let next = self.appended_through.next();
        // If no committed record has been appended to the current segment yet (only untracked
        // `KIND_TXN_CHUNK` / `KIND_TXN_ABORT` frames from aborted or in-flight chunked txns),
        // every committed record `<= appended_through` is already in an earlier sealed segment.
        // Sync any untracked frames in place rather than replacing the active segment (which
        // shares `first_commit_ts == next` and may hold an in-flight chunked txn's chunks).
        if next <= self.header.first_commit_ts {
            if self.untracked_dirty {
                self.sync_for_rollover().map_err(|_: Error| {
                    self.shared.fail();
                    Error::CommitOutcomeUnknown
                })?;
            }
            return Ok(());
        }
        let sealed = (|| {
            self.sync_for_rollover()?;
            self.next_segment(next)
        })();
        sealed.map_err(|_: Error| {
            self.shared.fail();
            Error::CommitOutcomeUnknown
        })
    }

    /// The current sync point: the appended-through timestamp and the current segment's handle.
    ///
    /// # Errors
    ///
    /// `CommitOutcomeUnknown` after a failure.
    pub fn sync_point(&self) -> Result<SyncPoint> {
        if self.shared.failed() {
            return Err(Error::CommitOutcomeUnknown);
        }
        Ok(SyncPoint {
            through: self.appended_through,
            file: self.handle.clone(),
            shared: self.shared.clone(),
        })
    }

    /// Appends a record and syncs it. `Ok` means the record is durable.
    ///
    /// # Errors
    ///
    /// As [`WalWriter::append_unsynced`], and `CommitOutcomeUnknown` if the sync fails.
    pub fn append(&mut self, record: &Record) -> Result<()> {
        self.append_unsynced(record)?;
        let took = self
            .shared
            .sync(self.handle.as_ref(), self.appended_through)?;
        self.last.sync += took;
        Ok(())
    }

    /// Appends a record without syncing it (ADR-0023 decision 2.2). A rollover first syncs the
    /// old segment (raising the synced-through timestamp to its last frame), then creates the
    /// new segment. The frame carries the synced-through timestamp (ADR-0023 decision 5).
    ///
    /// # Errors
    ///
    /// `TransactionTooLarge` (nothing written, the writer stays usable); `Poisoned` after an
    /// earlier failure (nothing written);
    /// `CommitOutcomeUnknown` if this write fails (the writer is then permanently failed; the
    /// frame may be partly written).
    pub fn append_unsynced(&mut self, record: &Record) -> Result<()> {
        if self.shared.failed() {
            return Err(Error::Poisoned);
        }
        let payload = encode_record(record);
        if payload.len() > MAX_RECORD {
            return Err(Error::TransactionTooLarge {
                size: payload.len(),
            });
        }
        let ts = record.commit_ts();
        self.write(&payload, ts, ts).map_err(|_| {
            self.shared.fail();
            Error::CommitOutcomeUnknown
        })
    }

    /// Appends an atomic `(CatalogRecord, CommitRecord)` pair in a single CRC32C-protected WAL
    /// frame (`KIND_CATALOG_AND_COMMIT`, `ADR-0060`) and syncs it durably.
    ///
    /// # Errors
    ///
    /// As [`WalWriter::append`].
    pub fn append_pair(&mut self, cat: &CatalogRecord, commit: &CommitRecord) -> Result<()> {
        if self.shared.failed() {
            return Err(Error::Poisoned);
        }
        let payload = encode_catalog_and_commit(cat, commit);
        if payload.len() > MAX_RECORD {
            return Err(Error::TransactionTooLarge {
                size: payload.len(),
            });
        }
        self.write(&payload, cat.commit_ts, commit.commit_ts)
            .map_err(|_| {
                self.shared.fail();
                Error::CommitOutcomeUnknown
            })?;
        let took = self
            .shared
            .sync(self.handle.as_ref(), self.appended_through)?;
        self.last.sync += took;
        Ok(())
    }

    /// Appends an atomic `(CatalogRecord, TxnCommitRecord)` pair in a single CRC32C-protected WAL
    /// frame (`KIND_CATALOG_AND_COMMIT` v2, `ADR-0060`, `ADR-0081`), pins the transaction's
    /// preceding chunk segments to `commit.commit_ts`, and syncs the frame durably.
    ///
    /// # Errors
    ///
    /// As [`WalWriter::append`].
    pub fn append_pair_chunked(
        &mut self,
        cat: &CatalogRecord,
        commit: &TxnCommitRecord,
    ) -> Result<()> {
        if self.shared.failed() {
            return Err(Error::Poisoned);
        }
        let payload = encode_catalog_and_txn_commit(cat, commit);
        if payload.len() > MAX_RECORD {
            return Err(Error::TransactionTooLarge {
                size: payload.len(),
            });
        }
        self.write(&payload, cat.commit_ts, commit.commit_ts)
            .map_err(|_| {
                self.shared.fail();
                Error::CommitOutcomeUnknown
            })?;
        self.shared
            .segments
            .note_chunk_committed(commit.txn_id, commit.commit_ts);
        let took = self
            .shared
            .sync(self.handle.as_ref(), self.appended_through)?;
        self.last.sync += took;
        Ok(())
    }

    /// Appends one chunk of a multi-record transaction (`KIND_TXN_CHUNK`, ADR-0081) without
    /// syncing or advancing `appended_through`. Returns `(payload_crc, segment_first_commit_ts)`
    /// so the caller can fold `payload_crc` into `chunks_crc` and retain the segment until commit
    /// or abort.
    ///
    /// # Errors
    ///
    /// `TransactionTooLarge` if the encoded chunk exceeds [`MAX_CHUNK`]; `Poisoned` after an
    /// earlier WAL failure; `CommitOutcomeUnknown` if the write fails (poisons the writer).
    pub fn append_chunk(&mut self, chunk: &TxnChunkRecord) -> Result<(u32, Timestamp)> {
        if self.shared.failed() {
            return Err(Error::Poisoned);
        }
        let payload = encode_txn_chunk(chunk);
        if payload.len() > MAX_CHUNK {
            return Err(Error::TransactionTooLarge {
                size: payload.len(),
            });
        }
        let crc = crate::crc32c(&payload);
        let seg_ts = self.write_untracked(&payload).map_err(|_| {
            self.shared.fail();
            Error::CommitOutcomeUnknown
        })?;
        self.shared
            .segments
            .note_chunk_appended(chunk.txn_id, seg_ts);
        Ok((crc, seg_ts))
    }

    /// Appends an optional abort marker (`KIND_TXN_ABORT`, ADR-0081) without syncing or advancing
    /// `appended_through`.
    pub fn append_abort(&mut self, txn_id: TxnId) -> Result<()> {
        if self.shared.failed() {
            return Err(Error::Poisoned);
        }
        let payload = encode_txn_abort(&TxnAbortRecord { txn_id });
        self.write_untracked(&payload).map(|_| ()).map_err(|_| {
            self.shared.fail();
            Error::CommitOutcomeUnknown
        })?;
        self.shared.segments.note_chunk_aborted(txn_id);
        Ok(())
    }

    /// Appends the final timestamped commit frame of a chunked transaction (`KIND_TXN_COMMIT`,
    /// ADR-0081) without syncing it (group commit syncs it via [`WalWriter::sync_point`]).
    pub fn append_txn_commit_unsynced(&mut self, commit: &TxnCommitRecord) -> Result<()> {
        if self.shared.failed() {
            return Err(Error::Poisoned);
        }
        let payload = encode_txn_commit(commit);
        if payload.len() > MAX_RECORD {
            return Err(Error::TransactionTooLarge {
                size: payload.len(),
            });
        }
        let ts = commit.commit_ts;
        self.write(&payload, ts, ts).map_err(|_| {
            self.shared.fail();
            Error::CommitOutcomeUnknown
        })?;
        self.shared.segments.note_chunk_committed(commit.txn_id, ts);
        Ok(())
    }

    fn sync_for_rollover(&mut self) -> Result<Duration> {
        let dur = if self.untracked_dirty {
            self.shared
                .sync_force(self.handle.as_ref(), self.appended_through)?
        } else {
            self.shared
                .sync(self.handle.as_ref(), self.appended_through)?
        };
        self.untracked_dirty = false;
        Ok(dur)
    }

    fn write_untracked(&mut self, payload: &[u8]) -> Result<Timestamp> {
        let framed_len = (FRAME_HEADER + payload.len()) as u64;
        let next_ts = self.appended_through.next();
        let rollover = self.frames > 0
            && next_ts > self.header.first_commit_ts
            && self.len + framed_len > self.current_segment_size;
        let mut synced = Duration::ZERO;
        if rollover {
            #[cfg(feature = "testing")]
            self.mark(Phase::Rollover);
            synced = self.sync_for_rollover()?;
            self.next_segment(next_ts)?;
        }
        let framed = self.header.frame(payload, self.synced_through());
        #[cfg(feature = "testing")]
        self.mark(Phase::Append);
        self.file.append(&framed)?;
        self.untracked_dirty = true;
        self.last = LastWrite {
            sync: synced,
            rollover,
        };
        self.len += framed.len() as u64;
        self.frames += 1;
        self.appended
            .fetch_add(framed.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(self.header.first_commit_ts)
    }

    /// Advances the WAL past `synced_ts` (made durable directly in the manifest, e.g. by a bulk
    /// load): syncs the current segment if non-empty, opens a fresh segment starting at
    /// `synced_ts + 1`, and raises `appended_through` and `durable` to `synced_ts`.
    ///
    /// # Errors
    ///
    /// `Poisoned` if the writer failed earlier; `CommitOutcomeUnknown` if the sync or segment
    /// creation fails (which poisons the writer).
    pub fn advance_to(&mut self, synced_ts: Timestamp) -> Result<()> {
        if self.shared.failed() {
            return Err(Error::Poisoned);
        }
        if self.frames > 0 {
            self.sync_for_rollover()?;
        }
        self.appended_through = synced_ts;
        self.shared
            .durable
            .fetch_max(synced_ts.get(), Ordering::Release);
        self.next_segment(synced_ts.next()).map_err(|_| {
            self.shared.fail();
            Error::CommitOutcomeUnknown
        })
    }

    /// Starts the segment at `first_commit_ts` (the old one is synced): a preallocated spare
    /// prepared outside the commit section ([`SpareMaker`]) is renamed to the segment's name and
    /// given its header (header sync, directory sync), so no zero-fill runs on the commit path;
    /// without a spare the segment is created (and preallocated) here.
    fn next_segment(&mut self, first_commit_ts: Timestamp) -> Result<()> {
        let (spare, planned_size) = {
            let mut slot = self
                .shared
                .spare
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let spare = slot.take();
            let planned_size = self.shared.next_segment_size.load(Ordering::Acquire);
            // Advance monotonically while holding `spare` so a concurrently waking `SpareMaker`
            // preallocates the doubled size and a late stale spare never regresses it.
            if self.preallocate {
                let next_after = planned_size.saturating_mul(2).min(self.segment_size);
                self.shared
                    .next_segment_size
                    .store(next_after, Ordering::Release);
            }
            (spare, planned_size)
        };
        let (file, header, actual_size) = match spare {
            // A failed rename (atomic: nothing renamed) drops the spare and falls back to the
            // inline creation (code review of 8b33d43, finding 3).
            Some(Spare {
                mut file,
                name,
                size,
            }) if self
                .vfs
                .rename(&name, &segment_name(first_commit_ts))
                .is_ok() =>
            {
                let header =
                    fresh_header(self.vfs.as_ref(), first_commit_ts, Some(self.header.salt));
                file.append(&header.encode())?;
                file.sync()?;
                self.vfs.sync_dir()?;
                self.shared.spares_used.fetch_add(1, Ordering::Relaxed);
                (file, header, size)
            }
            spare => {
                if let Some(Spare { file, name, .. }) = spare {
                    drop(file);
                    let _ = self.vfs.remove(&name);
                }
                let (file, header) = new_segment(
                    self.vfs.as_ref(),
                    first_commit_ts,
                    Some(self.header.salt),
                    self.preallocate.then_some(planned_size),
                )?;
                (file, header, planned_size)
            }
        };
        self.handle = file.sync_handle()?.into();
        self.file = file;
        self.header = header;
        self.current_segment_size = actual_size;
        self.len = HEADER_LEN as u64;
        self.frames = 0;
        self.untracked_dirty = false;
        self.shared.segments.push(first_commit_ts);
        Ok(())
    }

    /// The maker of preallocated spare segments (`None` without preallocation).
    pub fn spare_maker(&self) -> Option<SpareMaker> {
        self.preallocate.then(|| SpareMaker {
            vfs: self.vfs.clone(),
            shared: self.shared.clone(),
        })
    }

    /// Rollovers that used a spare segment (measurement).
    pub fn spares_used(&self) -> u64 {
        self.shared.spares_used.load(Ordering::Relaxed)
    }

    fn write(&mut self, payload: &[u8], first_ts: Timestamp, last_ts: Timestamp) -> Result<()> {
        let framed_len = (FRAME_HEADER + payload.len()) as u64;
        let rollover = self.frames > 0
            && self.len + framed_len > self.current_segment_size
            && first_ts > self.header.first_commit_ts;
        let mut synced = Duration::ZERO;
        if rollover {
            #[cfg(feature = "testing")]
            self.mark(Phase::Rollover);
            // The old segment is synced before the new one exists (decision 5: a tear can then
            // only be in the last segment).
            synced = self.sync_for_rollover()?;
            self.next_segment(first_ts)?;
        }
        // Framed after a rollover: the CRC carries the salt of the segment it goes into.
        let framed = self.header.frame(payload, self.synced_through());
        #[cfg(feature = "testing")]
        self.mark(Phase::Append);
        self.file.append(&framed)?;
        self.last = LastWrite {
            sync: synced,
            rollover,
        };
        self.appended_through = last_ts;
        self.len += framed.len() as u64;
        self.frames += 1;
        self.appended
            .fetch_add(framed.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

/// A header of this binary's format at `first_commit_ts` with a fresh salt, redrawn while it
/// equals `previous_salt`.
pub(super) fn fresh_header(
    vfs: &dyn Vfs,
    first_commit_ts: Timestamp,
    previous_salt: Option<u64>,
) -> SegmentHeader {
    let mut salt = vfs.random_u64();
    while Some(salt) == previous_salt {
        salt = vfs.random_u64();
    }
    SegmentHeader::new(first_commit_ts, salt)
}

/// Prefix of the names of spare segments ([`SpareMaker`]): not segment names, so readers never
/// see them; a writer's creation removes leftovers (names of a spare's exact shape,
/// `wal-spare-<n:020>.spare`, only).
pub const SPARE_PREFIX: &str = "wal-spare-";

/// Whether `name` has the shape of a [`SpareMaker`] spare's name, `wal-spare-<n:020>.spare`.
pub fn is_spare_name(name: &str) -> bool {
    name.strip_prefix(SPARE_PREFIX)
        .and_then(|rest| rest.strip_suffix(".spare"))
        .is_some_and(|digits| digits.len() == 20 && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// A preallocated, synced, unused file waiting to become the next segment.
pub(super) struct Spare {
    pub(super) file: Box<dyn VfsFile>,
    pub(super) name: String,
    /// Exact preallocated byte length of `file` so rollover sets `current_segment_size` to match.
    pub(super) size: u64,
}

impl std::fmt::Debug for Spare {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Spare")
            .field("name", &self.name)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// Prepares the next preallocated segment outside the commit section (moving the zero-fill
/// and its sync off the commit path): a background step calls [`SpareMaker::make`];
/// the writer's next rollover renames the spare to the segment's name and writes its header.
/// A spare is never log data: it is named `wal-spare-<n>.spare` (no segment name, so recovery's
/// reader never lists it), holds only zeros, and the next writer's creation (open, recovery)
/// removes leftovers. A crash after the rename leaves a segment whose header is torn or valid,
/// followed by zeros: a torn empty last segment or an empty one.
#[derive(Clone)]
pub struct SpareMaker {
    vfs: Arc<dyn Vfs>,
    pub(super) shared: Arc<WalShared>,
}

impl std::fmt::Debug for SpareMaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpareMaker")
            .field(
                "next_size",
                &self.shared.next_segment_size.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl SpareMaker {
    /// Rollovers that used a spare segment (an atomic load: a change tells that the spare
    /// was taken and the next one is to be made).
    pub fn spares_used(&self) -> u64 {
        self.shared.spares_used.load(Ordering::Relaxed)
    }

    /// Whether no spare is ready (and the WAL has not failed).
    pub fn needed(&self) -> bool {
        !self.shared.failed()
            && self
                .shared
                .spare
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none()
    }

    /// Creates the spare if none is ready: a preallocated file of the current adaptive target
    /// size, synced, the directory synced. Returns whether it made one. Takes no lock while
    /// writing.
    ///
    /// # Errors
    ///
    /// I/O errors (the half-made spare is removed on the next writer creation).
    pub fn make(&self) -> Result<bool> {
        if !self.needed() {
            return Ok(false);
        }
        // Back off after failures (code review of 8b33d43, finding 1): skip 2^k − 1 calls after
        // the k-th consecutive failure, and stop making spares after `MAX_SPARE_FAILURES` (the
        // rollover then creates its segment inline).
        let failures = self.shared.spare_failures.load(Ordering::Relaxed);
        if failures >= MAX_SPARE_FAILURES {
            return Ok(false);
        }
        if take_skip(&self.shared.spare_skip) {
            return Ok(false);
        }
        let size = self.shared.next_segment_size.load(Ordering::Acquire);
        let n = self.shared.spare_seq.fetch_add(1, Ordering::Relaxed);
        // Not `.tmp`: checkpoint cleanup deletes temporary files.
        let name = format!("{SPARE_PREFIX}{n:020}.spare");
        let made = (|| {
            let mut file = self.vfs.create_preallocated(&name, size)?;
            file.sync()?;
            self.vfs.sync_dir()?;
            Ok::<_, Error>(file)
        })();
        let file = match made {
            Ok(file) => {
                self.shared.spare_failures.store(0, Ordering::Relaxed);
                file
            }
            Err(e) => {
                // A partly written spare (ENOSPC during the zero-fill, a failed sync) is
                // removed at once; a failing removal is left to the next writer's creation.
                let _ = self.vfs.remove(&name);
                let k = self.shared.spare_failures.fetch_add(1, Ordering::Relaxed) + 1;
                self.shared
                    .spare_skip
                    .store((1u64 << k.min(20)) - 1, Ordering::Relaxed);
                return Err(e);
            }
        };
        let mut slot = self
            .shared
            .spare
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(Spare { file, name, size });
            return Ok(true);
        }
        drop(slot);
        drop(file);
        let _ = self.vfs.remove(&name);
        Ok(false)
    }

    /// Consecutive failed spare creations (0 after a success).
    pub fn failures(&self) -> u64 {
        self.shared.spare_failures.load(Ordering::Relaxed)
    }
}

/// Takes one skipped call off `skip` if any is left; returns whether one was taken. One
/// atomic update: two callers that both saw one skip left would otherwise wrap a
/// separate load and decrement to `u64::MAX`, which stopped preallocation for good.
pub(super) fn take_skip(skip: &AtomicU64) -> bool {
    let mut cur = skip.load(Ordering::Relaxed);
    let taken = loop {
        let Some(next) = cur.checked_sub(1) else {
            break false;
        };
        match skip.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break true,
            Err(actual) => cur = actual,
        }
    };
    #[cfg(test)]
    SKIPS_TAKEN.with(|n| n.set(n.get() + u64::from(taken)));
    taken
}

#[cfg(test)]
thread_local! {
    /// Skips this thread took through [`take_skip`] (batch C review, finding 7: a test pins
    /// that `SpareMaker::make` skips through its one atomic update).
    pub(super) static SKIPS_TAKEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Consecutive failed spare creations after which no spare is made any more.
pub const MAX_SPARE_FAILURES: u64 = 8;

/// Creates a segment of this binary's format with a fresh salt, redrawn while it equals
/// `previous_salt`; preallocated to `preallocate` zero bytes if given. The header (and the
/// zeros) are synced, then the directory.
pub(super) fn new_segment(
    vfs: &dyn Vfs,
    first_commit_ts: Timestamp,
    previous_salt: Option<u64>,
    preallocate: Option<u64>,
) -> Result<(Box<dyn VfsFile>, SegmentHeader)> {
    let header = fresh_header(vfs, first_commit_ts, previous_salt);
    let name = segment_name(first_commit_ts);
    if vfs.exists(&name)? {
        let tmp = format!("{SPARE_PREFIX}{:020}.spare", first_commit_ts.get());
        let mut file = match preallocate {
            Some(len) => vfs.create_preallocated(&tmp, len)?,
            None => vfs.create(&tmp)?,
        };
        file.append(&header.encode())?;
        file.sync()?;
        vfs.rename(&tmp, &name)?;
        vfs.sync_dir()?;
        return Ok((file, header));
    }
    let mut file = match preallocate {
        Some(len) => vfs.create_preallocated(&name, len)?,
        None => vfs.create(&name)?,
    };
    file.append(&header.encode())?;
    file.sync()?;
    vfs.sync_dir()?;
    Ok((file, header))
}

/// The salt of the newest segment before `first_commit_ts` with a valid header (current or of
/// another format), if it is a current one: the segment a new one at `first_commit_ts` follows.
pub(super) fn previous_salt(vfs: &dyn Vfs, first_commit_ts: Timestamp) -> Result<Option<u64>> {
    for (ts, name) in list_segments(vfs)?.into_iter().rev() {
        if ts >= first_commit_ts {
            continue;
        }
        match classify(&vfs.open_read(&name)?.read_at(0, HEADER_LEN)?) {
            SegmentClass::Current(h) => return Ok(Some(h.salt)),
            SegmentClass::Other(_) => return Ok(None),
            SegmentClass::Invalid => {}
        }
    }
    Ok(None)
}
