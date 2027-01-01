//! Durability for RizzDB (ADR-0002, ADR-0011, docs/internals/mvcc-and-transactions.md, docs/internals/storage-and-wal.md): the `Vfs` I/O seam, a simulated file
//! system, the logical WAL, component files, manifests (format 2), the checkpointer and recovery
//! v2. A manifest, WAL segment or record payload of another format is refused, never read
//! (`Error::UnsupportedFormat`, one check per kind).

pub mod blob;
pub mod checkpoint;
pub mod checksum;
pub mod codec;
pub mod components;
pub mod file_pool;
pub mod files;
pub mod history;
pub mod manifest;
pub mod meta;
pub mod probe;
pub mod record;
pub mod recovery;
pub mod sim;
#[cfg(feature = "testing")]
pub mod state;
pub(crate) mod sync;
#[cfg(feature = "testing")]
pub mod testing;
pub mod validation_error;
#[cfg(kani)]
mod verify_kani;
pub mod vfs;
pub mod wal;

pub use checkpoint::{CheckpointSource, Checkpointer};
pub use checksum::{crc32c, crc32c_append};
pub use codec::CodecError;
pub use file_pool::{FilePool, FilePoolStats};
pub use history::CatalogHistory;
pub use meta::{CatalogLifecycle, DurableMeta, TableMeta};
#[cfg(feature = "testing")]
pub use probe::{Phase, PhaseProbe};
pub use record::{
    CatalogChange, CatalogConflictContract, CatalogRecord, CommitRecord, MutationOp, Record,
    RowMutation, TxnAbortRecord, TxnChunkRecord, TxnCommitRecord,
};
pub use recovery::{InvalidRecordPolicy, RecoveryReport, Truncation};
pub use sim::{CrashMode, IoDelayHook, SimBatchFaults, SimHold, SimHolds, SimVfs};
#[cfg(feature = "testing")]
pub use state::{DurableState, TableState};
pub use validation_error::ReplayValidationError;
#[cfg(target_os = "linux")]
pub use vfs::IoUringFileRef;
#[cfg(unix)]
pub use vfs::{ConfinedDirCleanup, StdVfs};
pub use vfs::{
    IoBatchComplete, IoBatchSummary, IoReadSlot, LOCK_FILE, MAX_SLAB_BATCH_WAVE,
    ReadOnlyOverlayVfs, SyncHandle, Vfs, VfsFile, VfsLock, VfsReadFile, copy_export,
    execute_sequential_batch, io_uring_available, read_batch_into_slabs,
};

use std::sync::Arc;

use rizzdb_core::{Error, Result, Timestamp};

use crate::wal::WalWriter;

/// Configuration of a [`Durable`] database.
#[derive(Clone, Debug)]
pub struct DurableConfig {
    /// WAL segment size in bytes.
    pub segment_size: u64,
    /// Test instrumentation; `None` in production (only with the `testing` feature: build a
    /// `DurableConfig` with `..Default::default()`).
    #[cfg(feature = "testing")]
    pub phase_probe: Option<PhaseProbe>,
    /// What recovery does with a WAL record that fails validation (default `Fail`; see
    /// [`InvalidRecordPolicy::StopBefore`] for the operator option, which loses commits).
    pub invalid_record: InvalidRecordPolicy,
    /// Preallocate WAL segments (measured, default off): new WAL segments are written
    /// zero-filled and synced before use so a commit's `sync_data` does not record a size change
    /// ([`wal::WalWriter::create_with`]). When `segment_size > 1 MiB`, preallocation starts at
    /// `1 MiB` and doubles on rollover up to `segment_size` so small databases do not pay
    /// full-segment disk overhead up front.
    pub preallocate: bool,
}

impl Default for DurableConfig {
    fn default() -> Self {
        Self {
            segment_size: 64 * 1024 * 1024,
            #[cfg(feature = "testing")]
            phase_probe: None,
            invalid_record: InvalidRecordPolicy::Fail,
            preallocate: false,
        }
    }
}

/// The WAL writer of a durable database and its row-free meta state (checkpoints are taken from a
/// pinned snapshot). Checkpoints are written by a separate [`Checkpointer`], which the caller
/// locks on its own: the two touch disjoint files except for cleanup, which deletes only
/// rolled-over segments the writer never reopens.
///
/// [`Durable::commit`] checks only the meta rules ([`DurableMeta::validate`]); the row-level
/// rules are the caller's (ADR-0017 amendment 8) and are checked again by recovery, which fails
/// hard on a violating record.
/// Cloneable handle to append chunked-transaction WAL frames (`KIND_TXN_CHUNK`, `KIND_TXN_ABORT`,
/// ADR-0081) under the WAL append lock only, outside the engine's global commit lock.
#[derive(Clone)]
pub struct WalAppender {
    wal: Arc<crate::sync::Mutex<WalWriter>>,
}

impl std::fmt::Debug for WalAppender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalAppender").finish_non_exhaustive()
    }
}

impl WalAppender {
    /// Appends one chunk (`KIND_TXN_CHUNK`) without syncing or advancing `appended_through`.
    /// Returns `(payload_crc, segment_first_commit_ts)`.
    pub fn append_chunk(&self, chunk: &TxnChunkRecord) -> Result<(u32, Timestamp)> {
        self.wal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .append_chunk(chunk)
    }

    /// Appends an optional abort marker (`KIND_TXN_ABORT`) without syncing.
    pub fn append_abort(&self, txn_id: rizzdb_core::TxnId) -> Result<()> {
        self.wal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .append_abort(txn_id)
    }
}

/// The durable layer: the meta state (catalog and counters at the last applied record) and the
/// WAL writer. Recovery opens the authorities from the components and replays into them; the
/// live rows live in the authorities, not here.
pub struct Durable {
    meta: DurableMeta,
    wal: Arc<crate::sync::Mutex<WalWriter>>,
    report: RecoveryReport,
}

impl Durable {
    fn lock_wal(&self) -> crate::sync::MutexGuard<'_, WalWriter> {
        self.wal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Creates a database in an empty directory (or one holding only leftovers of an
    /// interrupted `create`; any other file, a sub-directory or a link fails it with
    /// `DirectoryNotEmpty`): `<1>.sys` and `MANIFEST-1` in format 2 and the first WAL segment.
    pub fn create(vfs: Arc<dyn Vfs>, config: DurableConfig) -> Result<(Durable, Checkpointer)> {
        #[cfg(feature = "testing")]
        probe::mark(config.phase_probe.as_ref(), Phase::Create);
        let (mut checkpointer, wal) = checkpoint::bootstrap_with(vfs.clone(), || {
            WalWriter::create_with(
                vfs,
                Timestamp::new(1),
                config.segment_size,
                config.preallocate,
            )
        })?;
        #[cfg(feature = "testing")]
        checkpointer.set_probe(config.phase_probe.clone());
        #[cfg(feature = "testing")]
        let wal = wal.with_probe(config.phase_probe);
        checkpointer.set_segments(wal.segment_list());
        let durable = Self {
            meta: DurableMeta::default(),
            wal: Arc::new(crate::sync::Mutex::new(wal)),
            report: RecoveryReport::default(),
        };
        Ok((durable, checkpointer))
    }

    /// The durable layer of a recovered database: its meta state at the recovered
    /// `visible_ts`, the WAL writer on the fresh segment ([`recovery::finish`]) and the report.
    /// Recovery itself is driven by the caller (the engine opens its authorities from the
    /// components; the test support's `MirroredDurable` uses a `recovery::FullStateTarget`).
    pub fn from_recovered(meta: DurableMeta, wal: WalWriter, report: RecoveryReport) -> Self {
        Self {
            meta,
            wal: Arc::new(crate::sync::Mutex::new(wal)),
            report,
        }
    }

    /// Cloneable handle for off-commit-lock chunk appends (`ADR-0081`).
    pub fn wal_appender(&self) -> WalAppender {
        WalAppender {
            wal: Arc::clone(&self.wal),
        }
    }

    /// The meta state at the last committed record; also the header of a checkpoint at its
    /// `visible_ts`.
    pub fn meta(&self) -> &DurableMeta {
        &self.meta
    }

    /// Validates a record against the meta state, appends it durably, then applies it to the
    /// meta state (DDL and tests; ADR-0023: every other commit appends with
    /// [`Durable::append`]). The caller assigns `commit_ts = meta().visible_ts + 1`.
    ///
    /// # Errors
    ///
    /// `Poisoned` after an earlier I/O failure, `InvalidRecord` naming the violated meta rule,
    /// `TransactionTooLarge`, or `CommitOutcomeUnknown` if the write or its sync failed.
    pub fn commit(&mut self, record: &Record) -> Result<()> {
        self.append(record)?;
        let sp = self.lock_wal().sync_point()?;
        sp.sync()?;
        Ok(())
    }

    /// Validates a record (the meta rules and the size limit), appends it **without syncing**
    /// and applies it to the meta state, whose `visible_ts` then means *appended through*
    /// (ADR-0023 decision 1). The caller assigns `commit_ts = meta().visible_ts + 1` and makes
    /// it durable through [`Durable::sync_point`].
    ///
    /// # Errors
    ///
    /// `Poisoned` after an earlier I/O failure (nothing written), `InvalidRecord` naming the
    /// violated meta rule, `TransactionTooLarge` (nothing changed in both cases), or
    /// `CommitOutcomeUnknown` if the write failed (the WAL is then permanently failed).
    pub fn append(&mut self, record: &Record) -> Result<()> {
        if self.lock_wal().poisoned() {
            return Err(Error::Poisoned);
        }
        self.meta
            .validate(record)
            .map_err(|reason| Error::InvalidRecord {
                reason: reason.to_string(),
            })?;
        self.append_validated(record)
    }

    /// Validates a record that passed validation (unsynced) and applies it to the meta state.
    pub(crate) fn append_validated(&mut self, record: &Record) -> Result<()> {
        self.lock_wal().append_unsynced(record)?;
        self.meta.apply(record);
        Ok(())
    }

    /// Validates the header of a chunked transaction commit (`KIND_TXN_COMMIT`, ADR-0081),
    /// appends it unsynced, and advances `meta` (`visible_ts`, `next_txn_id`, and per-table
    /// `next_sequence` via `max_seqs`).
    pub fn append_txn_commit(
        &mut self,
        commit: &TxnCommitRecord,
        max_seqs: &[(rizzdb_core::TableId, u64)],
    ) -> Result<()> {
        if self.lock_wal().poisoned() {
            return Err(Error::Poisoned);
        }
        self.meta
            .validate_chunked_header(commit.commit_ts, commit.txn_id, commit.catalog_version)
            .map_err(|reason| Error::InvalidRecord {
                reason: reason.to_string(),
            })?;
        self.lock_wal().append_txn_commit_unsynced(commit)?;
        self.meta
            .finish_chunked_commit(commit.commit_ts, commit.txn_id, max_seqs);
        Ok(())
    }

    /// Validates a `(CatalogRecord, CommitRecord)` pair sequentially against the meta state,
    /// appends BOTH inside a single CRC32C-protected WAL frame (`KIND_CATALOG_AND_COMMIT`,
    /// `ADR-0060`), syncs the frame durably, and applies both to the meta state.
    ///
    /// # Errors
    ///
    /// `Poisoned` after an earlier I/O failure, `InvalidRecord` naming the violated meta rule
    /// (nothing written), `TransactionTooLarge` (nothing written), or `CommitOutcomeUnknown` if
    /// the write or sync failed.
    pub fn commit_pair(
        &mut self,
        cat: &record::CatalogRecord,
        commit: &record::CommitRecord,
    ) -> Result<()> {
        if self.lock_wal().poisoned() {
            return Err(Error::Poisoned);
        }
        let cat_rec = Record::Catalog(cat.clone());
        let commit_rec = Record::Commit(commit.clone());
        let mut scratch = self.meta.clone();
        scratch
            .validate(&cat_rec)
            .map_err(|reason| Error::InvalidRecord {
                reason: reason.to_string(),
            })?;
        scratch.apply(&cat_rec);
        scratch
            .validate(&commit_rec)
            .map_err(|reason| Error::InvalidRecord {
                reason: reason.to_string(),
            })?;
        self.lock_wal().append_pair(cat, commit)?;
        self.meta.apply(&cat_rec);
        self.meta.apply(&commit_rec);
        Ok(())
    }

    /// Validates a `(CatalogRecord, TxnCommitRecord)` pair sequentially against the meta state,
    /// appends BOTH inside a single CRC32C-protected WAL frame (`KIND_CATALOG_AND_COMMIT` v2,
    /// `ADR-0060`, `ADR-0081`), syncs the frame durably, and applies both to the meta state.
    ///
    /// # Errors
    ///
    /// `Poisoned` after an earlier I/O failure, `InvalidRecord` naming the violated meta rule
    /// (nothing written), `TransactionTooLarge` (nothing written), or `CommitOutcomeUnknown` if
    /// the write or sync failed.
    pub fn commit_pair_chunked(
        &mut self,
        cat: &record::CatalogRecord,
        commit: &record::TxnCommitRecord,
        max_seqs: &[(rizzdb_core::TableId, u64)],
    ) -> Result<()> {
        if self.lock_wal().poisoned() {
            return Err(Error::Poisoned);
        }
        let cat_rec = Record::Catalog(cat.clone());
        let mut scratch = self.meta.clone();
        scratch
            .validate(&cat_rec)
            .map_err(|reason| Error::InvalidRecord {
                reason: reason.to_string(),
            })?;
        scratch.apply(&cat_rec);
        scratch
            .validate_chunked_header(commit.commit_ts, commit.txn_id, commit.catalog_version)
            .map_err(|reason| Error::InvalidRecord {
                reason: reason.to_string(),
            })?;
        self.lock_wal().append_pair_chunked(cat, commit)?;
        self.meta.apply(&cat_rec);
        self.meta
            .finish_chunked_commit(commit.commit_ts, commit.txn_id, max_seqs);
        Ok(())
    }

    /// Advances the WAL and durable metadata past a direct-run bulk load installed in the
    /// manifest at `load_ts` (no WAL frame is written for the bulk rows; a fresh WAL segment
    /// starts at `load_ts + 1`).
    ///
    /// # Errors
    ///
    /// As [`wal::WalWriter::advance_to`].
    pub fn advance_for_bulk_load(
        &mut self,
        table: rizzdb_core::TableId,
        load_ts: Timestamp,
        next_sequence: u64,
        next_txn_id: rizzdb_core::TxnId,
    ) -> Result<()> {
        self.meta.visible_ts = load_ts;
        self.meta.next_txn_id = self.meta.next_txn_id.max(next_txn_id);
        if let Some(t) = self.meta.tables.get_mut(&table) {
            t.next_sequence = t.next_sequence.max(next_sequence);
        }
        self.lock_wal().advance_to(load_ts)
    }

    /// The WAL's current sync point: every record appended so far and a handle that makes them
    /// durable with no lock held (ADR-0023 decision 2.3).
    ///
    /// # Errors
    ///
    /// `CommitOutcomeUnknown` after a WAL failure.
    pub fn sync_point(&self) -> Result<wal::SyncPoint> {
        self.lock_wal().sync_point()
    }

    /// Syncs the WAL and starts a new empty segment if the current one holds frames
    /// ([`wal::WalWriter::seal`]; a clean close).
    ///
    /// # Errors
    ///
    /// As [`wal::WalWriter::seal`].
    pub fn seal_wal(&mut self) -> Result<()> {
        self.lock_wal().seal()
    }

    /// [`Durable::seal_wal`], returning the WAL's `appended_through` (docs/internals/storage-and-wal.md: a
    /// backup's `T`). Every frame at or below it lies in a sealed segment; the current segment
    /// starts above it.
    ///
    /// # Errors
    ///
    /// As [`wal::WalWriter::seal`].
    pub fn seal_wal_through(&mut self) -> Result<Timestamp> {
        let mut wal = self.lock_wal();
        wal.seal()?;
        Ok(wal.appended_through())
    }

    /// The maker of preallocated spare segments (`None` without preallocation).
    pub fn wal_spare_maker(&self) -> Option<wal::SpareMaker> {
        self.lock_wal().spare_maker()
    }

    /// The WAL's segment list (the retained segments, measurement).
    pub fn wal_segment_list(&self) -> wal::SegmentList {
        self.lock_wal().segment_list()
    }

    /// Rollovers that used a prepared spare segment (measurement).
    pub fn wal_spares_used(&self) -> u64 {
        self.lock_wal().spares_used()
    }

    /// Every record at or below it is durable in the WAL (monotonic, frozen after a failure).
    pub fn synced_through(&self) -> Timestamp {
        self.lock_wal().synced_through()
    }

    /// Whether an earlier WAL failure poisoned the database (restart required).
    pub fn poisoned(&self) -> bool {
        self.lock_wal().poisoned()
    }

    /// What the last recovery found (default after `create`).
    pub fn recovery_report(&self) -> &RecoveryReport {
        &self.report
    }

    /// Durations of the WAL's `sync_data` calls since open (measurement).
    pub fn wal_sync_stats(&self) -> wal::SyncStats {
        self.lock_wal().sync_stats()
    }

    /// The last WAL append's sync duration and rollover (measurement).
    pub fn wal_last_write(&self) -> wal::LastWrite {
        self.lock_wal().last_write()
    }

    /// Encoded WAL frame bytes appended since open (docs/internals/storage-and-wal.md: checkpoint frequency follows WAL
    /// volume).
    pub fn appended_bytes(&self) -> u64 {
        self.lock_wal().appended_bytes()
    }

    /// The shared counter behind [`Durable::appended_bytes`], readable without the commit
    /// section.
    pub fn appended_counter(&self) -> Arc<std::sync::atomic::AtomicU64> {
        self.lock_wal().appended_counter()
    }
}
