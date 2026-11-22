# Phase 26 — Operations base

- **Status:** Draft (2026-11-22). One open question for the user ([Open questions](#open-questions)),
  then one agent review round.
- **Plan section:** [`docs/p2-plan.md#phase-26--operations-base`](../p2-plan.md)
- **ADRs (new, Proposed):**
  - [0036](../adr/0036-manifest-edit-log.md): the manifest as an edit log (format generation C,
    manifest v8). On acceptance it amends ADR 0012 ("Manifest") and ADR 0018 ("Manifest v2",
    install order).
  - [0037](../adr/0037-change-driven-storage-policy.md): flushes and level-0 merges driven by
    change volume, not by time or run counts. On acceptance it amends ADR 0014 decisions 4 and 9
    and ADR 0017's flushing bullet.
  - [0038](../adr/0038-vfs-directory-lock-and-export.md): a directory lock and a link-or-copy
    export primitive in the `Vfs`. On acceptance it amends ADR 0011 and ADR 0012
    (bootstrap leftovers).
  - [0039](../adr/0039-owned-sessions-and-engine-close.md): owned sessions and the engine's
    close.
  - [0040](../adr/0040-online-backup.md): online backup from a held manifest, linked or copied
    immutable files and a sealed WAL tail.
  - Relies on 0002, 0003, 0012, 0014, 0016, 0017, 0018, 0019 (lock hold and work bound), 0023
    (group commit, WAL sealing) and 0024.
- **Problems:** architecture review P9 (manifest and checkpoint costs) and P11 (server and backup
  blockers); P2 exit criterion 6, which closes P1 exit criterion 5's rate dependence (see
  decision 1 on the plan's wording).
- **Depends on:** Phase 20 (the plan's dependency); in practice Phase 25b closed (item B6), so
  that `p25b-post-1..3` are this phase's no-regression baseline (decision 12).
- **Size:** about 4 350 non-mechanical and 200 mechanical lines, ≈ 9 300–13 700 inserted at the
  ratios of Phases 23–25a: **above the plan's M**. The phase is split into **26a** (edit log,
  lock, change-driven policy: P9 and criterion 6) and **26b** (sessions, export, backup: P11),
  with a cut rule (decision 11, [Work items](#work-items)).

## Goal and exit criteria

The plan's four items, refined into checkable statements. "Locally" means the definition of done
plus the named targeted test; "GCP" means the run plan of [Measurement](#measurement).

### Phase 26a: manifest, lock, change-driven policy

1. **The manifest is an edit log** (ADR 0036).
   - An install appends one CRC-framed edit record to the current manifest file and syncs it
     (`sync_data`). It writes no other manifest bytes, creates no file and syncs no directory,
     except when it **rolls** (exit 1c).
   - **No directory listing on an install or cleanup path.** A new `CheckedVfs` counter
     `lists` counts `Vfs::list` calls. After `Engine::open`/`create` returns, it stays 0 through
     flushes, compactions, trivial moves, GC rewrites, backfill installs, lease extensions,
     checkpoints, runtime orphan scans and cleanups, in every success path
     (`installs_and_cleanups_list_nothing`, on row and column-primary tables, tiny settings).
     Error paths may list (the tolerant remove, `checkpoint.rs:280-292`); they are counted
     separately and reported.
   - **Bytes per install follow the edit, not the database** (deterministic):
     - a flush install of one table writes the same manifest bytes whether the database holds
       10 or 2 000 other runs (`flush_edit_bytes_ignore_other_runs`, exact equality);
     - in any sequence, the manifest bytes written are at most `2 × Σ edit-record bytes + S₀ +
       f × S`, where `S₀` is the first snapshot after open, `f` the rolls forced by failures and
       `S` the largest snapshot (`manifest_bytes_are_amortized`, a property test over random
       install sequences).
   - **1c. Rolls by volume:** a new `MANIFEST-<n>` with a snapshot is written when the current
     file's edit bytes reach `max(manifest_roll_min, snapshot bytes)` (1 MiB; tiny 4 KiB), on the
     first install after open, and after a failed append or sync. A roll is the only manifest
     write that syncs the directory.
   - Locally, with a release build, an install's median time with 2 000 runs in the database is
     at most 2 × its median with 10 runs (`nexdb-experiment manifest-install`, reported in a note;
     today it is linear in the runs).
2. **Format generation C** (decision 8; Phase 25b exit 11's pattern).
   - Manifest **v8** (`NXMAN\0\0\x08`): a snapshot frame in format 2's layout plus a salt,
     followed by edit frames ([Data formats](#data-formats)). WAL segment format 6, record
     payload 6, run files and index file v2 are unchanged.
   - A v7 manifest is refused with `Unsupported` ("a database written before Phase 26"), and
     nothing is deleted. Newer manifests are refused with `Unsupported`. Fixtures move one
     generation; `MANIFEST_V7` joins the old-format lists.
   - The recovery rules of the edit log hold, each with a test (ADR 0036 decision 4): a torn
     snapshot falls back to the previous manifest; a torn last edit is dropped; a CRC-valid edit
     after a torn one (a hole) is `CheckpointCorrupted`; a CRC-valid edit that does not decode or
     apply is `CheckpointCorrupted`, never a fallback.
3. **The storage policy reads no clock** (ADR 0037).
   - `LsmConfig::max_memtable_age` and the age rule (`storage.rs:417-428`) are deleted. An active
     memtable is frozen when it is full, by the budget rule, or when the WAL appended since its
     first entry reaches `checkpoint_wal_bytes`.
   - Level 0 is merged into level 1 only when its bytes reach the overlapping level-1 bytes
     (`l0_overlap_ratio`, default 1). Below that, `l0_trigger` runs are merged into one level-0
     run (an **intra-L0 merge**). `l0_stop` and the stall are unchanged.
   - **Deterministic gate:** the same 20 000-commit sequence, driven without an executor by
     `maintain()` and `maintain_storage()`, with the `SimClock` advanced 1 ms per commit and then
     1 s per commit, writes byte-identical totals per file kind (`.run`, `.sys`, `.idx`,
     manifest) and the same number of flushes, merges and installs
     (`storage_bytes_ignore_the_clock`; row and column-primary tables; fails before: the age rule
     freezes about 330 times at 1 s per commit and never at 1 ms).
4. **P2 criterion 6 on GCP** (closes P1 criterion 5's rate dependence).
   - **Gate (Phase 18's target, unchanged):** write amplification at 100 commits/s, debt
     included, is at most **10 × WAL-only**, as the median of `p26-post-1..3`.
   - **The protocol is equal work, the user's choice** (2026-11-22, decision log row 38; was
     open question 1): `wa-eq-100` commits the same 600 000 transactions at 100 commits/s that
     `wa-eq` commits at the default rate (≈ 1 000 commits/s), and both must also be within
     **1.2 ×** of each other ("follows change at every rate").
   - **Reported in every protocol:** the 600-s `wa-lsm-100` (P1's protocol, comparable with
     58.4 ×), the window ratio without debt at 30, 100 and ≈ 1 000 commits/s, and the bytes per
     source (WAL, flush, merge by kind, `.sys`, `.idx`, manifest).
5. **Directory lock** (ADR 0038).
   - `Engine::create` and `Engine::open` take the directory's lock before any other file
     operation. A second engine on the same directory gets `Error::DatabaseLocked`, whether in
     the same process or another one, on `StdVfs` and `SimVfs` (`second_open_is_locked`,
     `child_process_open_is_locked`).
   - The lock is released when the last `Session` or `Txn` of the engine drops, not when the
     `Engine` handle drops (exit 6). `SimVfs::crash` releases it.
   - The lock file `LOCK` is never deleted. The bootstrap's leftover removal
     (`checkpoint.rs:882-884`) and every cleanup skip it, and `holds_data` ignores it (tests).
   - Targeted stress: 200 iterations of 4 threads racing `Engine::open` on one `StdVfs`
     directory: exactly one wins each time (`open_race_has_one_winner`).

### Phase 26b: sessions, export, backup

6. **Owned sessions** (ADR 0039).
   - `Engine::session()` returns a `Session` that is `Clone + Send + Sync + 'static`. Its
     `begin`, `begin_read_only` and `read_at` return `Txn<'static>` (alias `OwnedTxn`), which is
     `Send + 'static` (compile-time assertions).
   - A test moves owned transactions into `std::thread::spawn` threads (not scoped), reads and
     commits there, and checks the results against the model (`owned_txns_cross_threads`).
   - **Close:** after the `Engine` handle drops, `Session::begin*` and every commit return
     `Error::Closed`. No WAL frame is appended after the close's seal. Reads of a live
     transaction keep working until it drops (`commits_after_close_are_refused`).
   - **Loom:** a model of one commit racing the close. Either the commit returns `Ok` and its
     frame precedes the seal, or it returns `Closed` and appends nothing
     (`close_races_commit`, in the loom command of the definition of done).
   - The borrowed API (`Engine::begin` → `Txn<'_>`) is unchanged: no existing call site changes
     outside `nexdb-txn`'s own `txn.rs` and `accessors.rs`.
   - Targeted stress: 1 000 iterations of 8 writers and a close (`close_stress`): no commit
     acknowledged after the close is lost on reopen, and nothing is appended after the seal.
7. **Export primitive** (ADR 0038).
   - `Vfs::export(name, len, dest, to, mode)` places the first `len` bytes of an immutable file
     in another directory: a hard link where `StdVfs` can make one (same file system, `len` the
     whole file), otherwise a synced copy. A link that fails with `EXDEV`, `EPERM` or `ENOTSUP`
     falls back to a copy.
   - The `Vfs` contract test (`crates/nexdb-log/tests/vfs_contract.rs`) gains export cases on
     both implementations: content, the durability of the copied bytes, a pending directory
     entry until `dest.sync_dir()` (`SimVfs` crash), the link and the copy fallback (`StdVfs`).
   - `CheckedVfs` forwards `lock`, `export` and `local_dir` (a test opens two engines through
     `CheckedVfs`-wrapped `StdVfs`).
8. **Online backup** (ADR 0040).
   - `Engine::backup(dest, options)` writes a database into an empty `dest` that `Engine::open`
     recovers to exactly the committed state at the backup's timestamp `T`, while commits,
     flushes, compactions, checkpoints and DDL continue.
   - **Equivalence** (`backup_equals_snapshot`): under 4 writer threads, with flushes and
     compactions forced between file exports (a test hook), the restored database equals the
     source's `read_at(T)`. It is checked table by table (row and column-primary), each index
     against a fresh build, and on the catalog. 50 local iterations with different seeds.
   - **No file a hold needs is deleted** (README invariant 6): files a compaction retires while
     the backup holds them stay until it ends, and are deleted by the next cleanup after
     (`backup_hold_defers_deletion`).
   - **Crash safety** (in the crash loop, item 26b/5): a halt at any operation of the backup
     leaves `dest` either refused at open (`ManifestMissing` or `NotADatabase`) or a complete
     backup that recovers to `T`. The source recovers normally. Part of a 300-run campaign.
   - **GCP** (`backup-nvme`, `p26-post-1..3`): a backup of a 1 M-row LSM database under
     100 commits/s on the same NVMe file system. Gates: linked bytes ≥ 95 % of the run bytes,
     and no `commit()` above 100 ms during the backup (criterion 2's bound). Reported: backup
     time, copied bytes, commit p50/p99 before and during, restore time, held bytes. The
     `backup-pd` copy to `pd-balanced` (another file system, so copies) is reported only.

### Both parts

9. **No regression** (`p26-post-1..3` against `p25b-post-1..3`, decision 12): e-shop paced p50s
   ≤ 1.1 × and closed-loop ops/s ≥ 0.95 ×; `lsm-reads` kinds ≤ 1.1 ×; `latency-lsm` commit p50
   ≤ 1.1 ×; `recovery-lsm` time ≤ 1.1 ×; no write stall in any run. A miss on an untouched path
   is checked against a control run before it is read as a regression (Phase 25's rule).
10. **Correctness.**
    - The full definition of done passes at every item, with loom, `NEXDB_LSM_TINY=1` and
      `NEXDB_STORAGE=column`.
    - Crash campaigns, local `release-checked`: **600 runs** after item 26a/3 (the edit log),
      **300** after 26a/4 (the policy) and **300** after 26b/5 (backup in the loop).
    - The targeted stress loops of exits 5, 6 and 8. **No "N consecutive full workspace runs"
      gate:** a flaky test is re-run alone under synthetic load (row 37's process note).
11. **Open items** (decision 2): decision log rows 33(d) (the LSM's open-fd bound) and 37(d) (the
    index-attach catch-up bound) stay P3 items; the P2 review brief lists them. Phase 26 reports
    the open run handles per million rows in `wa-eq` and `recovery-lsm`.

## Scope

**In:** exits 1–11; ADRs 0036–0040; format generation C; the bench's suites `ops-pre` and `ops`,
the latency harness's `--commits` stop and per-source byte lines, the `manifest-install` and
`backup` commands.

**Out:**
- **Incremental and point-in-time backups, restore tooling, backups to object storage.** A
  backup is a full copy (with links where possible); restore is `Engine::open` on it.
- **Server mode and its protocol** (P3). An owned stream or cursor that outlives one call (a
  `BatchStream` owning its transaction) is server work; `BatchStream<'t>` keeps borrowing.
- **DDL and maintenance through a `Session`.** They stay on `Engine`.
- **The open-fd bound** (row 33(d)) and the **catch-up bound** (row 37(d)): P3 (decision 2).
- **Locks on network file systems.** `flock` semantics on NFS are a known limit.
- **Converting row ↔ column-primary tables**, regrouping on trivial moves: as in Phase 25.

### Open items carried into this phase

| Item | Source | Where handled |
| --- | --- | --- |
| P1 criterion 5 "rate dependence open" (58.4 × at 100 commits/s) | P1 findings, P2 criterion 6 | Exits 3–4, ADR 0037 |
| Manifest install cost (listing, full rewrite, O(total runs)) | Architecture review P9; row 4 (install timing left to Phase 26) | Exit 1, ADR 0036 |
| No owned sessions, no lock file, no link or copy primitive | Architecture review P11 | Exits 5–8 |
| The 600-s WA run on Phase 25b's engine | Phase 25 exit 13 ("Phase 26 closes it") | Pre = `p26-pre-1` and `p25b-post-1..3` |
| LSM open-fd bound | Row 33(d) | Stays P3 (decision 2); reported |
| Index-attach catch-up bound | Row 37(d) | Stays P3 (decision 2) |
| A cheaper gate than 50 consecutive workspace runs | Row 37, process note | Exit 10 |

## Design

### Where the current code changes

| Area | Today | Phase 26 |
| --- | --- | --- |
| Install | `Checkpointer::install` lists the directory (`checkpoint.rs:504`), checks each new file against the listing (`:552`), encodes the whole manifest (`:639`), creates `MANIFEST-<n+1>`, syncs it and the directory (`:641-645`) | `install_edit` validates the edit, appends one frame and `sync_data`s; rolls by volume (exit 1) |
| Callers | `install_edit` in `lsm.rs:2206-2219` clones the whole manifest (`:2208`); the checkpoint builds a full `next` (`checkpoint_capture.rs:478-535`) | Callers pass a `ManifestEdit`; nothing clones the manifest |
| Lease | `extend_lease` lists and writes a full manifest (`checkpoint.rs:467-480`) | One `NextFileId` edit |
| Cleanup | lists the directory (`:693`) and the segments (`:748`); retired ids are matched to names through the listing (`:711-714`) | Retired `(id, kind)` pairs, known manifest numbers, the WAL's in-memory segment list |
| Retire after install | `retire_replaced` compares two whole manifests (`:826-835`) | The edit's removed files |
| Freezes | age rule (`storage.rs:417-428`, `LsmConfig::max_memtable_age`, `lsm.rs:140-141`) | WAL-retention rule |
| L0 | score = runs / `l0_trigger` (`compact.rs:112-127`); L0 merges take every L0 run plus overlapping L1 | Byte rule with intra-L0 merges |
| Directory | flat, no lock (`vfs.rs:17-62`) | `Vfs::lock`, `Vfs::export`, `Vfs::local_dir` |
| Transactions | `Txn<'e>` holds `&'e EngineInner` (`txn.rs:88-89`); `Engine::begin` (`accessors.rs:168-203`) | `EngineRef<'e>`; `Session` and `Txn<'static>` |
| Close | `Engine::drop` stops tasks and seals (`lib.rs:256-262`, `maintenance.rs:196-213`, `lib.rs:761-768`) | Plus a `closed` flag checked in the commit section; the lock lives in `EngineInner` |
| Backup | none | `Engine::backup` |

### Types and interfaces

#### Manifest edits (`crates/nexdb-log/src/manifest.rs`; item 26a/2)

```rust
/// One atomic change of the manifest: every op applies, or the record is not installed.
/// Invariant: applying a durable edit to the manifest it was validated against yields a
/// manifest that satisfies every rule of `ManifestV2::decode_checked`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestEdit {
    pub ops: Vec<EditOp>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditOp {
    /// A checkpoint: `checkpoint_ts` (not below the current) and the new system file.
    Checkpoint { checkpoint_ts: Timestamp, system: FileRef },
    /// One table's entry changed by today's `ComponentEdit` (`manifest.rs:1229`), or created
    /// by `ComponentEdit::Replace`.
    Table { table: TableId, edit: ComponentEdit },
    /// A dropped table's entry removed.
    RemoveTable { table: TableId },
    /// A derived entry set (`Some`) or removed (`None`).
    Derived { key: RepKey, state: Option<DerivedState> },
    /// The id lease raised (`ADR 0018 amendment 1`).
    NextFileId { next: FileId },
}
```

- `ComponentEdit` keeps its variants and `apply` rules. It gains an encoding (item 26a/2).
- The checkpoint's install (`checkpoint_capture.rs:476-535`) already computes one
  `ComponentEdit` per table and one `DerivedState` per representation. It now passes them as
  ops instead of building `next`. A table missing from the capture but present in the manifest
  gets `RemoveTable`, as the full replacement implies today.

#### Checkpointer (`crates/nexdb-log/src/checkpoint.rs`; items 26a/2–3)

```rust
impl Checkpointer {
    /// Validates `edit` against the current manifest, makes it durable (an appended frame, or a
    /// roll) and applies it. Returns the files the edit stopped referencing (the caller retires
    /// them once memory no longer uses them). Under the manifest mutex (rank 6), as today.
    pub fn install_edit(&mut self, edit: ManifestEdit) -> Result<InstallOutcome>;
    /// Holds the current manifest's files and WAL for a backup (ADR 0040). O(files).
    pub fn hold(&mut self) -> FileHold;
}

pub struct InstallOutcome {
    pub unreferenced: Vec<(FileId, FileKind)>,
    pub rolled: bool,
}

/// While alive, no file the held manifest references is deleted and no WAL segment that its
/// `min_replay_from` needs is deleted. Dropped by the backup; release takes the manifest mutex.
pub struct FileHold { /* id, the held ManifestV2, its min_replay_from */ }
```

- `install(next: ManifestV2)` is kept for recovery's re-persist and the test support. It is
  implemented as a roll (a snapshot of `next`), so it stays correct for whole manifests.
- `RetireQueue` holds `(FileId, FileKind)` (mechanical; every caller knows the kind).
- A referenced-file index `HashMap<FileId, (FileKind, FileRef)>`, maintained per edit, makes the
  "referenced once" and "same kind and reference" checks O(edit).
- The listing check of new files (`checkpoint.rs:551-554`) becomes `open_read(name)?.len() ==
  f.len` per new file: O(edit) I/O, and it also catches a wrong length.
- The manifest number comes from a counter, not a listing: the highest `MANIFEST-*` number
  recovery saw (or bootstrap's 1), plus one per roll attempt, including failed ones.
- `cleanup` deletes:
  1. retired `(id, kind)` names not referenced by the current manifest or any hold;
  2. manifests below the current number that this process knows of (recovery's listing and its
     own rolls), except `kept_manifests`;
  3. WAL segments whose successor starts at or below `min(current, holds) min_replay_from + 1`,
     from the WAL writer's in-memory segment list (`WalWriter` keeps it, seeded by recovery's
     listing, appended at rollover under the WAL's own state; a leaf lock).

  P0 checkpoints and `.tmp` files are removed only by recovery.

#### Change-driven policy (`crates/nexdb-txn/src/storage.rs`, `crates/nexdb-lsm/src/compact.rs`; item 26a/4)

```rust
pub struct LsmConfig {
    // removed: pub max_memtable_age: Duration,
    /// Level 0 is merged into level 1 once its bytes reach `l0_overlap_ratio ×` the
    /// overlapping level-1 bytes (1); below that, `l0_trigger` runs are merged within level 0.
    pub l0_overlap_ratio: u64,
    // unchanged: l0_trigger (4; tiny 2), l0_stop (12), checkpoint_wal_bytes (64 MiB), ...
}
```

`StorageView` gains `active_wal_from: Option<u64>`, the WAL append counter
(`Durable::appended_counter`, `lib.rs:226`) at the active memtable's first entry.

#### Vfs (`crates/nexdb-log/src/vfs.rs`; items 26a/1, 26b/2)

```rust
pub trait Vfs: Send + Sync {
    // ... existing methods ...
    /// Takes the directory's exclusive lock; held until the guard drops. Required (no
    /// default), so no wrapper can drop it silently.
    fn lock(&self) -> Result<Box<dyn VfsLock>>;
    /// Places the first `len` bytes of `name`, which the caller guarantees are durable and
    /// will never change, in `dest` as `to` (a new name). On `Ok` the content is durable in
    /// `dest`; its directory entry is durable after `dest.sync_dir()`. Default: a copy
    /// through `open_read`, `dest.create`, `append` and `sync`.
    fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str, mode: ExportMode)
        -> Result<Exported> { /* copy */ }
    /// The real directory behind this `Vfs`, if any (`StdVfs` links only into such a `dest`).
    fn local_dir(&self) -> Option<&std::path::Path> { None }
}

pub trait VfsLock: Send + Sync {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExportMode { #[default] LinkOrCopy, Copy }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exported { Linked, Copied { bytes: u64 } }
```

- **`StdVfs::lock`** opens `LOCK` (create if missing, never truncated) and calls
  `File::try_lock()`. On Unix this is `flock`, which locks an open file description, so a second
  open in the **same** process conflicts too. LevelDB and RocksDB use `fcntl` locks, which are
  per process, and keep a process-wide set of locked names for that reason
  (`refs/leveldb/util/env_posix.cc:492-497`; RocksDB `env/fs_posix.cc:190-210`). `flock` makes
  that set unnecessary. `WouldBlock` maps to `DatabaseLocked`, every other error to `Io`.
- **`SimVfs::lock`**: a `locked` flag in the shared `Inner` (`sim.rs:354-370`). Clones of one
  `SimVfs` behave as processes on one directory; `crash()` returns an unlocked instance (the
  process died). No file is created: the lock is not part of the crash model.
- **`StdVfs::export`**: with `LinkOrCopy`, `dest.local_dir()` set and `len` equal to the file's
  length, `fs::hard_link`; on `EXDEV`, `EPERM` or `ENOTSUP`, a copy. A copy reads through
  `read_into` in 1 MiB chunks, appends and `sync`s. **`SimVfs::export`** copies the source's
  **durable** content (an error if fewer than `len` bytes are durable: exporting unsynced bytes
  is a caller bug), creates the destination with that content already durable, and leaves its
  directory entry pending until `dest.sync_dir()`. It always reports `Copied` (decision 10).

#### Sessions (`crates/nexdb-txn/src/txn.rs`, `accessors.rs`, `lib.rs`; item 26b/1)

```rust
/// How a transaction reaches the engine: borrowed (`Engine::begin`) or shared (`Session`).
/// Covariant in `'e`; `Deref<Target = EngineInner>`.
pub(crate) enum EngineRef<'e> { Borrowed(&'e EngineInner), Shared(Arc<EngineInner>) }

pub struct Txn<'e> { pub(crate) engine: EngineRef<'e>, /* unchanged */ }
pub type OwnedTxn = Txn<'static>;

/// A handle for transactions that does not borrow the engine.
#[derive(Clone)]
pub struct Session { inner: Arc<EngineInner> }

impl Engine { pub fn session(&self) -> Session; }

impl Session {
    pub fn begin(&self) -> Result<OwnedTxn>;            // Err(Closed) after the close
    pub fn begin_read_only(&self) -> Result<OwnedTxn>;
    pub fn read_at(&self, ts: Timestamp) -> Result<OwnedTxn>;
    pub fn sync(&self) -> Result<Timestamp>;
    pub fn is_closed(&self) -> bool;
}
```

- New errors in `nexdb-core`: `Error::DatabaseLocked { message }` and `Error::Closed`.
- `EngineInner` gains `closed: AtomicBool` and `dir_lock: Box<dyn VfsLock>`, dropped last.
- Background tasks already hold a `Weak<EngineInner>` (`lib.rs:286-296`, `:795`), so a session
  keeps no task alive. `Engine::drop` stops them as today.
- ADR 0017's pin age limits apply to owned transactions unchanged: a client that keeps one open
  gets `SnapshotTooOld` like any old pin.

#### Backup (`crates/nexdb-txn/src/backup.rs`, new; item 26b/3)

```rust
#[derive(Clone, Copy, Debug, Default)]
pub struct BackupOptions { pub mode: ExportMode }

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackupReport {
    /// Every commit at or below it is in the backup, and none above it.
    pub backup_ts: Timestamp,
    pub files: u64,
    pub wal_segments: u64,
    pub linked_bytes: u64,
    pub copied_bytes: u64,
    /// Bytes of files retired during the backup that its hold kept.
    pub held_retired_bytes: u64,
}

impl Engine {
    /// Writes a backup into `dest`, which must hold no database (ADR 0040).
    pub fn backup(&self, dest: Arc<dyn Vfs>, options: BackupOptions) -> Result<BackupReport>;
}
```

### Data formats

#### Manifest v8 (generation C; ADR 0036)

```text
MANIFEST-<n:020>
  snapshot frame:
    magic       8   "NXMAN\0\0\x08"
    salt        8   random (Vfs::random_u64), new per file
    body           format 2's layout (today's ManifestV2 encoding after its magic)
    crc32c      4   over magic ‖ salt ‖ body (as today's seal)
  edit frame (0 or more):
    salt        8   the file's salt
    seq         8   1, 2, 3, ... within the file
    len         4   payload bytes (≤ MAX_MANIFEST_LEN)
    crc32c      4   over salt ‖ seq ‖ len ‖ payload
    payload        version u8 (1), op count u32, ops (tag u8 + fields)
```

- **Op tags:** 1 `Checkpoint`, 2 `Table` (a sub-tag per `ComponentEdit` variant: 1 `Replace`, 2
  `RaiseReplayFrom`, 3 `AddL0Runs`, 4 `InstallBackfill`, 5 `ApplyLevelEdit`), 3 `RemoveTable`,
  4 `Derived`, 5 `NextFileId`. Entries and run references reuse the snapshot's encoders. An
  unknown op tag or payload version is `Unsupported` ("written by a newer binary").
- **Size:** the roll rule keeps a file below `2 × snapshot + 1 MiB + one edit`; the whole file
  stays within `MAX_MANIFEST_LEN` (64 MiB), which is checked as today.
- **Validity of a file:** its snapshot frame is CRC-valid and passes `decode_checked`. Recovery
  uses the highest-numbered valid file (ADR 0012's rule, unchanged), then its edits.

#### Format generations and old files

| Generation | Phase | Manifest | WAL segment | Record payload | Run file | Index file |
| --- | --- | --- | --- | --- | --- | --- |
| B (today) | 25b | v7 | 6 | 6 | as 25a | v2 |
| **C** | 26a | **v8** (snapshot + edit log) | 6 | 6 | as 25a | v2 |

- No migration (D2). A v7 manifest is refused at open with `Unsupported`, naming Phase 26, and
  nothing is deleted. `create` on a directory with one refuses with `DatabaseExists`
  (`checkpoint.rs:857-881`'s pattern).
- `LOCK` is not an id-named, segment or manifest name: no reader parses it, and no cleanup
  touches it.

### Algorithms

#### Install (ADR 0036; item 26a/3)

Under the manifest mutex, as today:

1. **Validate** `edit` against `current` without changing it. Compute the touched entries' new
   values (`ComponentEdit::apply`, O(entry)) and check, in release builds too:
   - `checkpoint_ts` does not go back;
   - a file the current manifest references keeps its kind and reference;
   - each new file was allocated by this checkpointer (`[first_id, allocated)`) and exists with
     the recorded length (`open_read`);
   - each touched entry satisfies the structural rules;
   - no file is referenced twice (the referenced-file index).

   A violation is `CheckpointCorrupted` naming the manifest, and nothing is written.
2. **Roll or append.** A roll happens if the log is closed (after open or after a failure), or
   if its edit bytes reach `max(manifest_roll_min, snapshot bytes)`; it is RocksDB's
   proportional rule (`db/version_set.cc:6069-6073`, `TuneMaxManifestFileSize`).
   - **Roll:** create `MANIFEST-<next>`; write the snapshot of `current` with the edit applied;
     `sync`; `sync_dir`. The file is current once the directory sync returns.
   - **Append:** append one edit frame and `sync_data`. No directory sync: the file exists.
3. **Apply** the edit to `current` and the referenced-file index, and update the stats
   (`installs`, `manifest_bytes`, new: `edit_bytes`, `rolls`). Run the runtime orphan scan
   (`checkpoint.rs:579-619`) after a roll or an append, as after today's install.
4. **On failure:**
   - after a roll's create: remove the file and sync the directory, as today
     (`checkpoint.rs:647-661`);
   - after an append whose write or sync failed: the frame may or may not be durable. The log is
     **closed** (no further append to that file). The edit's new files are **stranded** (never
     deleted by this process), deletions are suspended, and the next install rolls. A restart
     may recover the edit or not; both states are consistent, since nothing the edit removed was
     deleted and nothing it added was deleted.

LevelDB's `VersionSet::LogAndApply` (`refs/leveldb/db/version_set.cc:777-859`) is the model:
one descriptor log per manifest, a snapshot when a new one is opened, one record per edit
synced before the version is installed. LevelDB names the current file through `CURRENT`
(`db/filename.cc:123-139`); NexDB keeps ADR 0012's "highest valid number" instead, which needs
no extra file.

#### Recovery of a manifest (item 26a/2)

1. Choose the highest-numbered file whose snapshot frame is valid; a torn or invalid snapshot
   falls back to the next lower file (unchanged).
2. Read edit frames in order. The first frame that is short or fails its CRC ends the log.
3. **Hole check:** the remaining bytes are searched for the file's 8-byte salt. Any match
   followed by a frame header with `seq` above the last applied one and a valid CRC is
   `CheckpointCorrupted` (an acknowledged edit after a tear cannot be dropped silently). This is
   the WAL's salted-tear rule applied to the manifest. A single writer appends a frame only after
   the previous one synced, and after a failure it never appends to the file again, so a genuine
   tear is always the last frame.
4. A CRC-valid frame that does not decode or whose ops fail to apply is `CheckpointCorrupted`. It
   is not a fallback to the previous file, because cleanup may already have deleted the files
   that file needs.
5. The final manifest must pass `decode_checked`, else `CheckpointCorrupted`.
6. The chosen file is never appended to by the recovering process: its first install rolls.
   Recovery's re-persist (`install(next)`) is a roll.

#### Freeze and level-0 rules (ADR 0037; item 26a/4)

The age rule's place in the storage step (`storage.rs:415-428`) takes the **WAL-retention
rule**: freeze the active memtable if `wal_appended − active_wal_from ≥ checkpoint_wal_bytes`.
The full-memtable and budget rules are unchanged. The checkpoint task stays volume-driven
(`storage.rs:520-530`), and representation files keep Phase 14's volume rule (`persist.rs:158-175`).
After this change, no storage, checkpoint or persistence decision reads the clock; the clock is
read only for pin ages, stall timeouts and backoffs.

Level 0, when it holds at least `l0_trigger` runs:
- with `B0` its bytes and `O` the bytes of the level-1 runs overlapping its key hull: if `O = 0`
  or `B0 × l0_overlap_ratio ≥ O`, today's L0 merge (every L0 run plus the overlapping L1 runs
  into level 1, or a trivial move);
- otherwise an **intra-L0 merge**: every L0 run into one level-0 run, placed at the first removed
  run's position (`ComponentEdit::ApplyLevelEdit` at level 0 already supports it,
  `manifest.rs:1277-1288`). The drop rule at the horizon is unchanged; tombstones stay unless no
  older run overlaps their key range (`compact.rs:37-44`). RocksDB's intra-L0 compaction
  (`PickIntraL0Compaction`) is the precedent; it is cited from general knowledge, not from
  `refs/`.
- Termination (`compact.rs:27-33`): an intra-L0 merge does not move entries down. It strictly
  decreases the number of L0 runs, and no new run arrives without new writes, so the sequence of
  steps still ends.

Cost per flushed byte: an intra-L0 merge rewrites about `log_l0_trigger(L1 overlap / flush size)`
times (≈ 2.8 for a 0.7 MB flush against 32 MiB). The L0 merge then costs at most
`1 + l0_overlap_ratio` per L0 byte. Both depend on bytes only.

#### Close (ADR 0039; item 26b/1)

`Engine::drop`:
1. `closed.store(true, Release)`;
2. stop the tasks (unchanged);
3. take the commit section and seal the WAL (`lib.rs:761-768`).

Inside the commit section, before a transaction is assigned a timestamp, the committer reads
`closed` (Acquire). If it is set, the commit returns `Closed` and appends nothing. The seal and
that check are serialized by the section, so no frame follows the seal. `Session::begin*`
checks `closed` first. `EngineInner::drop` (the last `Arc`) releases the directory lock.

#### Backup (ADR 0040; item 26b/3)

1. `dest.lock()`. `dest` must hold no database (no valid manifest, `holds_data` false, no names
   but `LOCK`), otherwise `DatabaseExists`. Refuse with `Poisoned` on a poisoned engine.
2. **Hold** (manifest mutex): `M = current` and a `FileHold` on M's files and on WAL from
   `M.min_replay_from + 1`.
3. **Seal** (commit section): `Durable::seal_wal` (`wal.rs:1170-1188`) syncs the current segment
   and starts a new one. `T` is the sealed segment's `appended_through`. The hold comes first, so
   every component of M has `replay_from ≤ T`. A hold taken after the seal could include a flush
   above `T` without its WAL records, which would break atomic publication (README invariant 2)
   in the restore.
4. **List** the source once and pick the segments from the one that holds `M.min_replay_from + 1`
   through the last one starting at or below `T`. All are sealed, so they are immutable.
5. **Export** every file M references (runs, `.sys`, `.idx`, `.tbl`) at its recorded length, and
   each chosen segment at its length, with `options.mode`. Then `dest.sync_dir()`.
6. **Manifest last:** write `dest`'s `MANIFEST-<M.n>` as a v8 snapshot of M with a fresh salt,
   `sync`, `dest.sync_dir()`. A crash before this point leaves `dest` without a valid manifest
   (refused at open).
7. Drop the hold and release `dest`'s lock. On an error, drop the hold, remove the files this
   backup created in `dest` (best effort), and return the error.

Restore is `Engine::open(dest)`: recovery replays `(M.min_replay_from, T]` from the copied
segments, which end cleanly at `T`. RocksDB's checkpoint (`utilities/checkpoint/checkpoint_impl.cc`)
is the model: file deletions disabled (`:480`), immutable files linked, others copied
(`:733-742`), the result renamed into place (`:552`). NexDB disables deletions only for the held
files, and writes the manifest last instead of renaming a staging directory, because the `Vfs`
has no directories.

### Concurrency

- **Installs** stay serialized by the manifest mutex (rank 6, ADR 0019). The hold under it is
  shorter: one `sync_data` instead of `sync` plus `sync_dir`, and no listing or full encode.
- **`FileHold`** creation and release take the manifest mutex: O(files) to create, O(1) to
  release. A hold is dropped only by the backup's own code, never while a store or authority
  lock is held.
- **The WAL's segment list** is a leaf lock written at rollover (inside the commit section, which
  ADR 0003 allows for rollover) and read by cleanup and backup.
- **The backup's seal** is one WAL sync and rollover inside the commit section, like
  `seal_on_close`. It is the backup's only hold of the section and is bounded by one `fsync`
  (exit 8's 100 ms gate measures it).
- **Close vs commit:** the `closed` flag is set before the seal, and committers read it inside
  the section (loom model `close_races_commit`).
- **The directory lock** is taken before any other file operation of `open`/`create`, and
  released at `EngineInner`'s drop, after every task has stopped.

## Measurement

### Cost model of criterion 6 (from `p25-post-1`'s `wa-lsm-100`)

`docs/experiments/raw/p25-post-1/wa-lsm-100.txt`, 600 s at 99.7 commits/s on a 1 M-row LSM
table. Logical bytes ≈ 2.2 MB, WAL ≈ 5.4 MB (2.44 ×).

| Source | Today | Mechanism |
| --- | --- | --- |
| Flushes | 10 (all age freezes), 7.0 MB of runs | `max_memtable_age` 60 s |
| Merges | 12, 249 MB | each L0 merge of 4 small runs rewrites the overlapping L1 (random keys overlap all of it) |
| Window total | 110.2 × logical (45 × WAL) | runs ≈ 42.7 × the WAL bytes |
| Debt (forced flush, L0 drain, settle) | +26.4 × logical (55.7 MB) | the drain rewrites L1, and the settle cascades into L2 |
| **With debt** | **136.6 × logical = 56 × WAL-only** | target ≤ 10 × |

After ADR 0037, in the same 600 s: the WAL (≈ 5.4 MB) stays below `checkpoint_wal_bytes`, and the
memtable reaches its 16 MiB size at most once. So there are 0–1 flushes and no merge in the
window, and the window ratio is ≈ 1.0–2.4 × WAL. The debt is protocol-dependent (open
question 1):

| Protocol | Estimate at 100 commits/s | Notes |
| --- | --- | --- |
| (a) P1's: 600 s, forced drain | ≈ 14–15 × | the drain (≈ 39 MB) and its cascade (≈ 26 MB) are charged to 2.2 MB of change; **expected miss** |
| (b) Equal work, recommended: 600 000 commits at 100 and at ≈ 1 000 commits/s | ≈ the default rate's 6–7 × (Phase 18: 6.1–6.5 × at 600 s; P1, debt included: 6.0 ×) | with no clock in the policy, both rates produce the same flush and merge sequence (exit 3), and the drain is a few percent of 24 MB of change |
| (c) Amortized debt: flush, plus each L0 byte charged `1 + l0_overlap_ratio` | ≈ 5 × | no drain, so the deferred work is modeled, not done |

### Run plan

At decision log row 25's rates (`c3-standard-4-lssd` Spot, $0.08–0.09 an hour).

| Run | Commit | Suite and content | Duration | Estimate |
| --- | --- | --- | --- | --- |
| `p26-pre-1` | item 26a/0's last commit (bench only, engine unchanged) | `ops-pre`: `wa-eq-100` (≈ 100 min), `wa-eq` (≈ 10), `wa-lsm-100` (10.5), `wa-lsm-30` (10.5), build | ≈ 140 min | ≈ $0.20 |
| `p26-post-1..3` | item 26b/6's commit | `ops`: `ops-pre` plus `eshop-nvme`, `eshop-paced-nvme`, `latency-lsm`, `lsm-reads`, `recovery-lsm`, `backup-nvme`, `backup-pd` | ≈ 160 min | 3 × ≈ $0.23 |
| Control (only if the kernel differs from `p25b-post`'s) | Phase 25b's close | `columns` | ≈ 45 min | ≈ $0.07 |
| Contingency: one repeat | | `ops` | ≈ 160 min | ≈ $0.23 |
| **Total** | | | | **≈ $1.2; cap $2.0** |

- **Batches:** `p26-pre-1` alone, then `p26-post-1..3` as one batch (≈ $0.7). Each batch is far
  under the delegation's $5. P2's total budget is ≈ $20; spend is reported from billing at the
  close (row 25), not from these estimates.
- **Pre for the no-regression gates** is `p25b-post-1..3` (decision 12). If Phase 25b's close
  moves its results, the coordinator re-points exit 9 before `p26-post-1`.
- The criterion-6 runs stay on `SimVfs` (row 4: a byte ratio); `backup-*` and `recovery-lsm` run
  on the real disks.
- The user chose protocol (b), so `wa-eq-100` and `wa-eq` run in both suites (≈ $0.4).

### References

Read for this draft:
- **LevelDB** (`refs/leveldb`, at `2946558`):
  - `db/version_set.cc:777-859`, `LogAndApply`: one descriptor log per manifest, a snapshot
    (`WriteSnapshot`, `:1069`) when a new log is opened, one record per edit synced before the
    version is installed; `ReuseManifest` (`:994-1023`) appends to the old log only below a size
    limit.
  - `db/filename.cc:123-139`, `SetCurrentFile`: `CURRENT` written through a temporary file and
    a rename. NexDB keeps "highest valid number" instead.
  - `db/db_impl.cc:225-245`, `RemoveObsoleteFiles`: the live set is `pending_outputs_` plus every
    live version's files, but it lists the directory each time (`GetChildren`), which NexDB's
    cleanup stops doing.
  - `util/env_posix.cc:469-497`, `LockFile`: `fcntl(F_SETLK)` plus a process-wide set, because
    `fcntl` locks do not conflict within one process.
- **RocksDB** (sparse clone at `883ce9c`, outside `refs/`; to be added to `docs/references.md`):
  - `db/version_set.cc:6069-6073`, `TuneMaxManifestFileSize`: a new manifest once the old one
    grows by a set percentage over its last compacted size. This is the roll rule.
  - `utilities/checkpoint/checkpoint_impl.cc`: `DisableFileDeletions` (`:480`); linking
    immutable files and copying the rest, with a link failure falling back to copies
    (`:733-742`); renaming the staging directory into place (`:552`).
  - `env/fs_posix.cc:190-210` and `:862-920`: `fcntl` locks plus a process-wide map, for the same
    reason as LevelDB.

Cited from general knowledge, not in the local `refs/`; the reviewer should check them:
- **RocksDB** `PickIntraL0Compaction` (`db/compaction/compaction_picker_level.cc`): merges level-0
  files among themselves when the L0→L1 merge is blocked or too costly.
- **SQLite** `os_unix.c` (the comment on POSIX advisory locks being released by any `close` of
  the file in the process) and the online backup API (`sqlite3_backup_step`, which copies pages
  and restarts when the source changes). NexDB's backup needs no restart, because its files are
  immutable and the hold keeps them.
- `flock(2)`: locks belong to the open file description; Rust's `File::try_lock` uses it on
  Unix.

## Test plan

Each exit's tests, with the item that adds them. "Fails before" tests are checked on the item's
parent commit (Phase 24's retro).

- **Exit 1 (26a/2–3):** `installs_and_cleanups_list_nothing` (fails before);
  `flush_edit_bytes_ignore_other_runs` (fails before); `manifest_bytes_are_amortized` (property,
  seeds via `NEXDB_SEED`); `rolls_at_volume` (the rule's boundary, and a roll after open and
  after a failure); `failed_append_closes_the_log` (`SimVfs::fail_syncs_matching("MANIFEST-")`:
  the edit's files are stranded, deletions are suspended, the next install rolls, a crash then
  recovers either state); `retire_by_edit` (a compaction's inputs are retired from the
  outcome); the `manifest-install` note.
- **Exit 2 (26a/2):** `v7_manifest_is_refused` (nothing deleted; `create` says
  `DatabaseExists`); `newer_manifest_is_refused`; `torn_snapshot_falls_back`;
  `torn_last_edit_is_dropped`; `edit_after_tear_is_corruption` (the hole check);
  `invalid_edit_is_corruption` (CRC-valid, fails to apply); `unknown_op_is_unsupported`; the
  golden encoding of each op.
- **Exit 3 (26a/4):** `storage_bytes_ignore_the_clock` (fails before);
  `wal_retention_freezes_quiet_memtable` (the WAL rule bounds replay without the age rule);
  `intra_l0_merge_keeps_versions` (property against `merge_all` at random horizons, with
  tombstones over older L1 runs); `l0_merge_when_bytes_reach_overlap`; the model differential and
  the work-bound tests under tiny settings; the deleted age tests listed in a note.
- **Exit 4 (26b/6):** the GCP runs; a local dry run of `wa-eq-100` at 10 000 commits checks the
  report lines.
- **Exit 5 (26a/1):** `second_open_is_locked` (`SimVfs`, `StdVfs`, through `CheckedVfs`);
  `child_process_open_is_locked` (a test binary re-executed as a child on the same directory);
  `crash_releases_the_lock`; `lock_file_survives_bootstrap_and_cleanup`;
  `holds_data_ignores_lock`; `open_race_has_one_winner` (200 iterations). Tests that kept two
  engines open on one directory are rewired, and listed in a note.
- **Exit 6 (26b/1):** compile-time `Send + 'static` assertions; `owned_txns_cross_threads`;
  `commits_after_close_are_refused`; `lock_held_until_last_session`; loom `close_races_commit`;
  `close_stress` (1 000 iterations).
- **Exit 7 (26b/2):** the `Vfs` contract's export cases on both implementations;
  `export_falls_back_to_copy` (`StdVfs` to a directory on another file system where the test host
  has one, otherwise an injected `EXDEV` through a test seam); `sim_export_requires_durable_bytes`.
- **Exit 8 (26b/3–5):** `backup_equals_snapshot` (50 seeds); `backup_hold_defers_deletion`;
  `backup_refuses_nonempty_dest`; `backup_during_index_build` (the restore resumes the build);
  `backup_after_ddl` (a table created and one dropped between the hold and the seal);
  `backup_crash_points` (halts at every operation of one backup, as `build_crash_points` does);
  the crash loop's backup stream (item 26b/5).
- **Exit 10:** the campaigns and stress loops above; the definition of done at every item.

## Decisions

Resolved by agent judgment under the P2 delegation; the open question is listed separately.

1. **Which criterion.** The plan says "criterion 5's rate dependence". That is **P1's**
   criterion 5 ("write amplification follows change, not size"; P1 findings: "rate dependence
   open", 58.4 × at 100 commits/s). **P2's criterion 6** closes it (Phase 25's spec says the same,
   exit 13). The plan's wording is kept, and this spec gates P2 criterion 6.
2. **Rows 33(d) and 37(d) stay in P3.** The fd bound needs its own decision (an fd cache, or
   coalescing small runs on trivial moves, which is a compaction-shape change beyond the volume
   rule). At P2's scales, with the raised `ulimit -n`, it is not reached. ADR 0037's intra-L0
   merge reduces small L0 runs but not the trivially moved runs of insert-only loads, which are
   the 24 runs per million lines. The catch-up bound is a liveness defect of index attach, not
   operations. Phase 26 reports open run handles (exit 11).
3. **Edits, not diffs.** The record carries the caller's `ComponentEdit`, so a flush logs its runs
   and not its table's whole entry. A generic diff of `current` and `next` would log
   O(table's runs) per flush.
4. **No fallback past a valid broken edit** (ADR 0036 decision 4). A torn tail is dropped; a
   CRC-valid edit that does not apply is corruption, because the older manifests it would fall
   back to may already be deleted.
5. **The first install after open rolls**, so no process appends after another's tear.
6. **The age rule goes, with no time-based replacement.** ADR 0017's flushing bullet ("memtables
   retained only by pins older than 60 s are flushed") becomes "memory retained by pins is bounded
   by the write buffer and its budget rule". The WAL-retention rule bounds replay. This amends
   ADRs 0014 and 0017 through ADR 0037.
7. **`l0_overlap_ratio = 1`.** A ratio of 1 gives the lowest write cost per byte in the model
   (≈ 4.8 rewrites at L0/L1 against ≈ 6.8 at 4). Level 0 can then hold up to L1's overlap in one
   run plus up to `l0_trigger` flushes; reads check one more run, behind its Bloom filter
   (exit 9's `lsm-reads` gate).
8. **Format generation C** bumps only the manifest magic: the WAL, payload, run and index formats
   do not change (Phase 25's decision 13: bump only what changes).
9. **`flock`, a lock file that is never deleted, and no holder information.** Deleting a lock file
   lets a second process lock a new inode while the first still holds the old one. A holder's pid
   in the file is on the cut list, since the lock does not depend on it.
10. **`SimVfs` exports by copy only.** A link model across two simulated directories adds nothing
    the crash model can check, since both have the same durability. Links are tested on `StdVfs`.
11. **Split into 26a and 26b, and the cut rule.** 26a carries the P2 exit criterion and P9; 26b
    carries P11. Item 26b/6 measures both parts together, so the GCP batch is paid once. Cut
    rule: at the checkpoint after item 26a/3, if `A = git diff --shortstat <26a/0's last
    commit>..<26a/3's last commit> -- crates/` insertions project the phase above 15 000 lines
    (`A ÷ (26a/1–3's estimate 1 750 × 2.6 + 200) × 13 700`), the cut list applies in order. If it
    is not enough, the coordinator decides; moving a plan item (for example backup) to P3 goes to
    the user.
12. **No-regression pre = `p25b-post-1..3`** (Phase 25's decision 15 pattern). Only the
    criterion-6 runs, which `p25b-post` lacks, need `p26-pre-1`.
13. **Backup holds, not a global deletion switch.** RocksDB's `DisableFileDeletions` stops all
    deletion. A hold keeps only the held manifest's files and WAL, so a long backup does not keep
    every compaction's inputs.
14. **The hold comes before the seal** (algorithm step 3; atomicity of the restore).
15. **`Txn<'e>` keeps its lifetime, through `EngineRef`.** A second transaction type would
    duplicate most of `txn.rs` (2 100 lines) and every `Reader` implementation; a generic handle
    parameter would touch the 85 `Txn<'…>` sites in other files. The enum's `Deref` is one
    predictable branch per engine access (exit 9's commit p50 gate).

## Open questions

1. **Decided by the user on 2026-11-22: (b), equal work** (decision log row 38). **Protocol of criterion 6 at 100 commits/s** (the user's: decision log row 6 forbids an agent
   from changing how a target is measured after seeing data; this spec was written after
   `p25-post`'s 600-s figure). The target, ≤ 10 × WAL-only at 100 commits/s with debt, is the
   same in every option.
   - **(a) Keep P1's protocol** (600 s, forced L0 drain): expected ≈ 14–15 ×, a recorded miss.
     The drain charges one rewrite of level 1 and its cascade to 2.2 MB of change, whatever the
     policy.
   - **(b) Equal work (recommended):** 600 000 commits at 100 commits/s and at the default rate,
     each with P1's debt. The gate is ≤ 10 × at 100 commits/s and within 1.2 × of the default
     rate. It measures "follows change at every rate" directly, and follows the equal-work rule
     of row 23. It costs ≈ $0.4 more and takes ≈ 100 min per run.
   - **(c) Amortized debt** in the 600-s window: cheap, but the deferred merges are modeled, not
     done.

   Whatever the answer, the 600-s figure of (a) is reported next to the gate.

## Work items

**Process.**
- Status goes `Pending` → `Implemented` → `Reviewed`. Commits carry `Work-Item: phase-26a/<#>` or
  `phase-26b/<#>`.
- Each item is meant to stay within about 500 changed lines, mechanical lines counted separately.
- Review rounds follow items 26a/0–1, 26a/2–3, 26a/4, 26b/1–2, 26b/3–5.
- Items marked **deep** are reviewed at `ultra`, the others at `high`.
- Each round checks that every acceptance test exists, and that the "fails before" tests fail on
  the item's parent commit.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 26a/0 | Bench pre: the latency harness's `--commits N` stop and per-source byte lines (WAL, flush, merge by kind, `.sys`, `.idx`, manifest); `CheckedVfs` `lists` counter (counted, not yet asserted); `manifest-install` command; suites `ops-pre` and `ops` (without `backup-*`); open run handles reported; `p26-pre-1` | Lines present on today's engine; a dry run of the suites (`NEXDB_SUITE_DRY=1`); `p26-pre-1` in a note | Phase 25b closed | Pending | |
| 26a/1 | Directory lock: `Vfs::lock` (required), `StdVfs` `flock`, `SimVfs` flag, `CheckedVfs` and test wrappers forward; taken first in `create`/`open`; `DatabaseLocked`; `LOCK` skipped by bootstrap and cleanup | Exit 5's tests; the rewired tests in a note; DoD | 26a/0 | Pending | |
| 26a/2 | **deep** Manifest v8: snapshot frame with salt, `ManifestEdit`/`EditOp` and their codec, recovery's read (tail, hole check, invalid edit), generation C and fixtures (≈ 200 mechanical) | Exit 2's tests; goldens; DoD | 26a/1 | Pending | |
| 26a/3 | **deep** `install_edit`: validation by the referenced-file index and `open_read` lengths, append or roll, failure rules, manifest counter, cleanup without listing (retired `(id, kind)`, known manifests, the WAL's segment list), holds' data structure (no user yet); callers converted (checkpoint capture, LSM installs, lease, retire by outcome); crash loop's install hook on edits; **the cut checkpoint**; **600-run crash campaign** | Exit 1's tests (the `lists` counter now asserted); campaign passes; projected total in a note | 26a/2 | Pending | |
| 26a/4 | **deep** Change-driven policy: WAL-retention freeze replacing the age rule; byte rule and intra-L0 merges; ADR 0037's amendments; **300-run crash campaign** | Exit 3's tests; differential and work-bound tests under tiny settings; campaign passes | 26a/3 | Pending | |
| 26b/1 | **deep** Owned sessions: `EngineRef`, `Session`, `OwnedTxn`; `closed` flag, `Closed`, the lock moved into `EngineInner`; loom model | Exit 6's tests; loom passes; DoD | 26a/4 | Pending | |
| 26b/2 | `Vfs::export`, `local_dir`; `StdVfs` link and copy fallback; `SimVfs` durable copy; forwarding | Exit 7's tests | 26b/1 | Pending | |
| 26b/3 | **deep** Online backup: `FileHold` in cleanup, hold-then-seal, export, manifest last, error cleanup, `BackupReport` | Exit 8's local tests but the crash loop's | 26b/2 | Pending | |
| 26b/4 | Bench: `backup` command (`--dir`, `--dest`, `--rows`, `--commit-rate`, `--copy`), suite `ops` gains `backup-nvme` and `backup-pd` | A local run on `StdVfs` with a restore check; dry suite | 26b/3 | Pending | |
| 26b/5 | Crash loop: a backup stream (backups into a second `SimVfs` at random points, halted on either side; the restore checked against the model at `T`); `backup_crash_points`; **300-run crash campaign** | Campaign passes | 26b/4 | Pending | |
| 26b/6 | Measurement: `p26-post-1..3` (plus the control if needed); `docs/experiments/phase-26-results.md` | Exits 4, 8 (GCP part) and 9 met, or each miss recorded | 26b/5 | Pending | |

**Size.** Non-mechanical estimates per item (code and the main tests), mechanical lines separate:

| Item | 26a/0 | 26a/1 | 26a/2 | 26a/3 | 26a/4 | 26b/1 | 26b/2 | 26b/3 | 26b/4 | 26b/5 | 26b/6 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Lines | 300 | 250 | 650 (+200) | 850 | 450 | 350 | 300 | 650 | 150 | 300 | 100 |

26a/3 is above the 500-line guide: the install, the cleanup and its callers must land together,
since a half-converted checkpointer would list and write full manifests on some paths. It is
reviewed at `ultra`.

- **Phase 26a:** ≈ 2 500 non-mechanical plus 200 mechanical, ≈ 5 450–7 950 inserted at 2.1–3.1 ×.
- **Phase 26b:** ≈ 1 850, ≈ 3 900–5 750 inserted.
- **Together** ≈ 9 300–13 700 inserted, above L (Phase 24b inserted 8 368).

**Cut list** (decision 11), applied in order until the projection is at most 15 000:
1. Hard links: `StdVfs::export` copies only (`Exported::Linked` stays in the type). Exit 8's
   linked-bytes gate is recorded as cut; backups cost a copy (≈ −120 × 3.1).
2. `backup-pd` and the copy-fallback test through a second file system; the injected-`EXDEV`
   test stays (≈ −60).
3. `Session::read_at` and `Session::sync` (`begin` and `begin_read_only` stay; ≈ −40).
4. The `manifest-install` timing command; the byte gates of exit 1 stay (≈ −80).

**Not on the list:** the edit log's recovery rules, the hole check, the lock, the close's loom
model, the backup's hold, and the crash campaigns.

## Risks

- **The edit log's failure rules are new recovery code.** An append that fails after its bytes
  reached the disk leaves an edit that recovery may or may not see. The mitigations:
  - the log closes and the next install rolls;
  - the edit's files are stranded, and deletions are suspended;
  - `failed_append_closes_the_log` crashes both ways;
  - 26a/2–3 are deep, and the 600-run campaign runs with manifest sync faults.
- **The hole check costs a scan of a torn file's tail.** The scan is bounded by the file
  (≤ 64 MiB) and runs only after a tear.
- **The intra-L0 merge changes read paths.** Level 0 holds up to L1's overlap in one run. A
  reader checks one more run, behind its Bloom filter (`lsm-reads` gate). Space holds up to one
  extra L1 of bytes while merges catch up.
- **Removing the age rule moves ADR 0017's guarantee** from time to memory. A quiet table under a
  long read-only pin keeps its memtable until the WAL rule fires. The write buffer's budget rule
  bounds the memory.
- **Criterion 6 may still be missed under equal work.** The expectation (≈ 6–7 ×) is a model;
  a miss is recorded, and the 600-s figure is reported next to the gate either way.
- **Hard links share inodes.** A link is safe only for files that are never written again. Every
  exported kind is write-once (runs, `.sys`, `.idx`, `.tbl`, sealed segments; segments are never
  reused, row 36(b)). The active segment and manifests are never exported.
- **A backup's seal is a WAL sync inside the commit section,** and a failed seal poisons the WAL
  (`wal.rs:1182-1187`), as every failed WAL sync does. Exit 8 measures the hold.
- **Lock semantics on unusual file systems** (NFS, some FUSE): `flock` may be local-only. This is
  a known limit, documented in ADR 0038.
- **Test churn from the lock:** tests that kept two engines on one `SimVfs` must be rewired.
  Item 26a/1 lists them.
- **No-regression noise** on untouched paths: control run first (Phase 25's rule).

## Known limits

- Backups are full: every byte is linked or copied. There is no incremental or point-in-time
  restore.
- A backup's destination is a separate `Vfs` directory. A backup into the source directory is
  refused.
- `flock` on network file systems is not a guarantee.
- `BatchStream` borrows its transaction; an owned stream for a server is P3.
- The open-fd bound (row 33(d)) is unchanged.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| | | | |

## Retro

Filled in at phase close.
