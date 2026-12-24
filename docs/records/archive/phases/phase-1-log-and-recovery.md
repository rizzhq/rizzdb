# Phase 1 — Logical log and recovery (M1)

- **Status:** Implemented (2026-11-01; approved 2026-10-31)
- **Plan section:** [`docs/prototype-plan.md` → Phase 1](../prototype-plan.md#phase-1--m1-logical-log-and-recovery-2-weeks)
- **ADRs accepted with this spec:** 0001 (in-memory authoritative state), 0002 (logical WAL,
  checkpoints), 0011 (Vfs and simulation; the `Executor` part is implemented in Phase 2),
  0012 (catalog, DDL, manifest). ADR-0002 and ADR-0012 are edited to match this spec before
  acceptance (no PK map in checkpoints; recovery re-persists replayed records instead of
  truncating).
- **Rules relied on from ADRs accepted in later phases** (quoted; if they change, this spec is
  revisited):
  - ADR-0003: commits are serialized; `commit_ts = last_commit_ts + 1`; a commit is published
    only after its WAL record is durable; if the WAL write or fsync fails, the call returns
    `CommitOutcomeUnknown` and the engine enters a read-only poisoned state that only a restart
    clears.
  - ADR-0004: `RowId` sequences per `(table, partition)`; high-water marks are recovered as the
    maximum of the checkpoint value, replayed records + 1 and the highest live sequence + 1.
  - ADR-0006: after recovery, the GC horizon equals `visible_ts`; no older snapshots exist.

## Goal and exit criteria

Phase 1 makes committed state durable and recoverable. It builds the I/O seam (`Vfs`), a
simulated filesystem that models crashes, the WAL, checkpoints, manifests and recovery. There
are no concurrent transactions yet (Phase 2): the durable layer receives already-validated
commits in order.

Exit criteria:

1. **Crash safety.** For random histories and a halt at a random I/O step (during bootstrap,
   commits, rollovers, checkpoints or recovery itself), followed by a simulated crash
   (torn writes, lost unsynced data, lost directory operations), recovery succeeds and the
   recovered state equals the reference model's state after commit `k`, for some `k` with
   `last_acknowledged <= k <= last_written`. A halt before `create` returned leaves either a
   directory that `open` reports as `NotADatabase` (and `create` then accepts) or an empty
   database at `visible_ts = 0`. Checked for at
   least 5 000 seeded runs in CI, with coverage minimums per crash-point category.
2. **Failure semantics.** An injected write or fsync error makes `commit` return
   `CommitOutcomeUnknown` and poisons the database; later commits and checkpoints fail with
   `Poisoned`. After crash and recovery, the state equals the model after commit `k - 1` or `k`
   (where `k` is the failed commit), and commits acknowledged after a later restart survive a
   further crash.
3. **Identity.** No `RowId` sequence or `TxnId` that appears in a durable record is reused
   after any number of crash/recover cycles.
4. **Idempotent recovery.** Opening a recovered database again without new commits yields the
   same state, the same file names and the same file contents.
5. **Corruption is detected, never silently skipped.** A flipped byte in a non-tail WAL frame
   that recovery must replay, a missing first or middle WAL segment, a checkpoint whose length
   or CRC does not match, or a record that violates the state rules makes recovery fail with a
   corruption error. No input bytes make the decoders panic. (A lost **last** segment is not
   detectable from the files alone; this is an accepted limitation, see Implementation notes.)
6. Codec round-trip property tests pass.

## Scope

**In scope:** new crate `rizzdb-log` with `Vfs`, `StdVfs`, `SimVfs`, record types and codec,
WAL writer and reader, durable state, checkpoints, manifests, bootstrap, recovery and orphan
cleanup; the `Durable` facade that later phases build on; two read-only accessors on the
Phase 0 model; the crash-recovery test harness.

**Out of scope:** transactions, conflict detection, snapshots and pins (Phase 2); the
commit stream to secondary representations (Phase 4); group commit; DDL other than
`create_table`; background or concurrent checkpointing (P0 checkpoints are synchronous and
called explicitly); the `Executor` trait (Phase 2).

## References studied

- `refs/leveldb/doc/log_format.md`, `refs/leveldb/db/log_reader.cc`: CRC over type and data,
  zero-filled trailers skipped. RizzDB uses one frame per record (no 32 KB block fragmentation),
  because records are bounded at 16 MiB and simplicity matters more than block alignment.
- `refs/leveldb/db/version_set.cc`, `db_impl.cc` (`RemoveObsoleteFiles`): manifest as the
  single list of live files; obsolete files deleted only after the new manifest is durable.
- `refs/sqlite/src/wal.c`: a per-file header and salt values reject frames left over from an
  earlier generation of the file. RizzDB never reuses a segment file, but each segment has a
  header with its `first_commit_ts`, checked against the file name.
- `refs/sqlite/src/test_vfs.c`, `refs/tigerbeetle/src/testing/storage.zig`: fault-injecting
  storage; TigerBeetle's per-sector fault model informed `SimVfs` crash behavior.
- The "fsyncgate" behavior of Linux (a failed fsync can drop dirty pages while they stay
  readable) motivates recovery re-persisting everything it replays.

## Design

### Crate layout

```text
crates/rizzdb-log/src/
├── lib.rs          # re-exports, Durable facade
├── vfs.rs          # Vfs, VfsFile traits; StdVfs
├── sim.rs          # SimVfs (public: later phases' tests use it)
├── codec.rs        # binary encoding of values, rows, schema, records, state
├── record.rs       # CommitRecord, CatalogRecord, RowMutation, CatalogChange
├── wal.rs          # segment writer and reader
├── state.rs        # DurableState
├── checkpoint.rs   # checkpoint and manifest formats, checkpointer
└── recovery.rs     # recovery and orphan cleanup
```

Dependencies: `rizzdb-core`, `crc32c`, `thiserror`, `rand`, `rand_chacha` (for `SimVfs`).

### Errors (added to `rizzdb_core::Error`)

```rust
CommitOutcomeUnknown,                  // WAL write or fsync failed; the commit may or may not be durable
Poisoned,                              // after CommitOutcomeUnknown; restart required
TransactionTooLarge { size: usize },   // encoded record > 16 MiB
InvalidRecord { reason: String },      // Durable::commit got a record that violates the state rules
Io { op: &'static str, file: String, message: String },
WalCorrupted { file: String, offset: u64, reason: String },
CheckpointCorrupted { file: String, reason: String },
ManifestMissing,                       // WAL segments with valid frames exist, but no valid manifest
NotADatabase,                          // open() on a directory without a database
DatabaseExists,                        // create() on a directory that holds a database
```

### Vfs

A `Vfs` is one flat directory. Names are plain file names, not paths.

```rust
pub trait Vfs: Send + Sync {
    fn create(&self, name: &str) -> Result<Box<dyn VfsFile>>;   // fails if it exists
    fn open(&self, name: &str) -> Result<Box<dyn VfsFile>>;     // existing file, read + append
    fn list(&self) -> Result<Vec<String>>;                     // sorted
    fn rename(&self, from: &str, to: &str) -> Result<()>;      // replaces `to`
    fn remove(&self, name: &str) -> Result<()>;
    fn sync_dir(&self) -> Result<()>;
}

pub trait VfsFile: Send {
    fn len(&self) -> Result<u64>;
    fn read_all(&self) -> Result<Vec<u8>>;
    fn append(&mut self, data: &[u8]) -> Result<()>;
    fn sync(&mut self) -> Result<()>;
}
```

- `StdVfs` wraps a real directory. It is the only code allowed to use `std::fs`, with a
  module-level `#[allow(clippy::disallowed_methods)]` and a comment citing ADR-0011.
  `sync_dir` opens the directory and calls `sync_all`.
- Errors map to `Error::Io`.

### SimVfs

In-memory, deterministic (seeded), shareable (`Clone` = same underlying state). Models a
conservative POSIX filesystem (ADR-0011). The rules:

1. **Inodes.** Directory entries map names to file objects. There are **current** entries and
   **durable** entries. `create`, `remove` and `rename` change current entries only;
   `sync_dir()` copies current entries to durable entries. A file removed or replaced only in
   current entries stays reachable, with its content, through its durable entry.
2. **Content.** Each file object has **current** content and **durable** content. `append`
   changes current content; `sync()` copies current content to durable content.
3. **Failed sync.** If `sync()` fails (injected), the file's unsynced bytes become *lost*: they
   stay readable in current content at their offsets but never become durable, even after a
   later successful `sync()` (which persists only bytes appended after the failure). On a crash,
   lost bytes keep their offsets and become zero; later bytes do not move.
   A failed `sync_dir()` leaves pending entries non-durable; a later successful `sync_dir()`
   persists them.
4. **Crash** (`crash(&self, seed) -> SimVfs`) returns a new filesystem in which **everything is
   both current and durable**:
   - Each directory operation since the last successful `sync_dir` survives independently with
     probability 1/2, applied in original order to the durable entries; an operation whose
     source no longer exists is skipped.
   - Each surviving file's length is chosen uniformly among the durable length, the current
     length, and every 512-byte sector boundary between them. Within that length, each sector
     where durable and current content differ takes the durable or the current version with
     probability 1/2 each; bytes present in neither, and lost bytes, are zero.
   - `create` of a name whose durable entry still points to an older file object makes a new
     object; whichever directory operations survive decide which object the name refers to.
5. **Faults.** `fail_writes(p)` makes `append` fail with probability `p`, after writing a
   random prefix of the data to current content. `fail_syncs(p)` makes `sync` and `sync_dir`
   fail with probability `p`.
6. **Halt.** `ops()` counts every `Vfs` and `VfsFile` call, reads included. `halt_after(n)`
   makes call `n + 1` and every later call return `Error::Io { message: "halted" }`.
   Coverage categories come from the phase probe (see Durable facade), not from `last_op()`.

### Records and codec

```rust
pub enum Record { Commit(CommitRecord), Catalog(CatalogRecord) }

pub struct CommitRecord {
    pub commit_ts: Timestamp,
    pub txn_id: TxnId,
    pub catalog_version: CatalogVersion,   // current at commit_ts (ADR-0002)
    pub mutations: Vec<RowMutation>,       // non-empty, sorted by (table, row_id), one per row
}

pub struct RowMutation { pub table: TableId, pub row_id: RowId, pub op: MutationOp }
pub enum MutationOp { Put(Row), Delete }   // Put = full after-image (insert or update)

pub struct CatalogRecord {
    pub commit_ts: Timestamp,
    pub catalog_version: CatalogVersion,   // the version this change produces
    pub change: CatalogChange,
}

#[non_exhaustive]
pub enum CatalogChange { CreateTable(TableDef) }   // index DDL added in Phases 4–5
```

Read-only commits produce no record, so `mutations` is never empty.

The codec is hand-written (Q1), little-endian, without padding, and **deterministic** (equal
values always encode to equal bytes):

- Integers fixed width (`u8`, `u16`, `u32`, `u64`, `i64`); lengths and counts as `u32`.
- Strings: `u32` byte length + UTF-8 bytes. JSON: its normalized text as a string; decoding
  re-parses it and rejects text that does not normalize to itself.
- `f64`: its bits. Decoding rejects non-canonical bits (any NaN other than the canonical one,
  and `-0.0`), so encoded data always round-trips through `F64`.
- `Value` tag byte: `0` Null, `1` Bool (+ `u8` 0/1), `2` Int64, `3` Float64, `4` Text, `5` Json.
- `DataType` tag byte: `0` Int64, `1` Float64, `2` Bool, `3` Text, `4` Json.
- `MutationOp` tag byte: `0` Put (+ row), `1` Delete.
- `RowId`: `partition_id: u32`, `sequence: u64`. `Row`: `u32` count + values.
- `TableDef`: `id: u32`, name, `u32` column count, columns (name, type tag, nullable `u8`),
  `primary_key: u16`.
- Record payload: `format_version: u8` (= 1), `kind: u8` (`1` Commit, `2` Catalog), fields in
  declaration order. `CatalogChange` tag: `0` CreateTable.
- Decoding is total: malformed input (truncation, bad tag, invalid UTF-8, invalid JSON,
  trailing bytes, a count larger than the remaining input allows) returns an error. It never
  panics and never allocates more than the input length allows.

### WAL

- **Segment file** `wal-{first_commit_ts:020}.log`. Header (16 bytes): magic `NXWAL\0\0\x01`
  (the last byte is the segment format version) + `first_commit_ts: u64`. The header must match
  the name.
- **Frame:** `len: u32 | crc32c: u32 | payload`, CRC over the 4 `len` bytes then the payload
  (ADR-0002). A frame is invalid if `len == 0`, `len > 16 MiB`, it extends past the end of the
  file, the CRC does not match, or the payload does not decode.
- **Writer** (`WalWriter`):
  - `append(&Record) -> Result<()>`: encode; if larger than 16 MiB return
    `TransactionTooLarge` (nothing written, not poisoned). If the current segment already holds
    at least one frame and would exceed `segment_size` (Q2) with this frame, roll over first.
    A segment that holds no frames is never rolled over, so an oversized frame goes alone into
    an empty segment. Append the frame, `sync()`, and return `Ok` only after the sync succeeded.
  - **Rollover:** `create` the new segment `wal-{commit_ts}`, append and sync its header, then
    `sync_dir()`, before appending the frame.
  - Any I/O error inside `append` (including rollover) poisons the writer and returns
    `CommitOutcomeUnknown`. A poisoned writer returns `Poisoned` for every call.
- **Reader** (`read_wal(vfs, after: Timestamp) -> Result<WalScan>`):
  - Lists `wal-*.log` in name order. A segment whose **successor's** `first_commit_ts` (from
    its file name) is `<= after + 1` holds only records `<= after`; it is skipped without
    reading. The remaining segments are read in order and their headers checked.
  - **Contiguity:** yielded records have `commit_ts > after`; the first is `after + 1` and each
    next one `prev + 1`, across segments. Records `<= after` at the start of the first read
    segment are skipped after validation. Each read segment's header `first_commit_ts` must be
    exactly the next expected timestamp at that point, except the first read segment, whose
    header must be `<= after + 1`. Any gap is `WalCorrupted`.
  - **Tail:** at the first invalid frame in the **last** segment, the reader checks whether a
    valid frame starts at any later offset. Candidate offsets may be pre-filtered cheaply
    before the CRC is computed, but only on a plausible `len`, `format_version == 1`, a known
    `kind`, and `commit_ts > ` the last valid record's. If no later frame is valid, the tail is
    torn and `WalScan.torn_tail = true`. **Any** later valid frame, or an invalid frame in a
    non-last segment, is `WalCorrupted`.
  - A last segment shorter than its header, or with an invalid header and no valid frame after
    it, counts as a torn empty segment.

### Durable state

`DurableState` is the Phase 1 stand-in for the authoritative store (ADR-0001); Phase 2/3
replace its row storage with version chains.

```rust
pub struct DurableState {
    pub visible_ts: Timestamp,
    pub catalog_version: CatalogVersion,
    pub tables: BTreeMap<TableId, TableState>,
    pub next_txn_id: TxnId,                                // 0 in the empty state
}
pub struct TableState {
    pub def: TableDef,
    pub created_at: Timestamp,
    pub next_sequence: u64,                                // partition 0 only
    pub rows: BTreeMap<RowId, (Timestamp, Row)>,           // latest version and its commit_ts
    pk: BTreeMap<Value, RowId>,                            // derived, never persisted (Q4)
}
impl DurableState {
    pub fn validate(&self, record: &Record) -> Result<(), String>;
    pub fn apply(&mut self, record: &Record);              // after validate succeeded
}
```

`validate` checks, against the state before the record:

- `commit_ts == visible_ts + 1`.
- Commit records: `catalog_version` equals the current one; `mutations` is non-empty, sorted by
  `(table, row_id)`, at most one per row; every table exists; every `row_id` has
  `partition_id == 0`; every `Put` passes `check_row`; a `Put` to an existing row keeps its
  primary key; a `Delete` targets an existing row; after applying **all** mutations, primary
  keys are unique (checked with the PK map, so a delete and a re-insert of the same key in one
  record are fine). Sequences of new rows are not checked against `next_sequence`, because
  aborted inserts leave gaps.
- Catalog records: `catalog_version == current + 1`; the table id is the next one and the name
  is new; the definition validates.

Tombstoned rows are dropped from `rows`, so the rules cannot detect reuse of a deleted
`RowId`; the high-water marks prevent it, and that is enough for P0.

`apply` advances `visible_ts`, the catalog version, `next_sequence` to
`max(next_sequence, sequence + 1)`, and `next_txn_id` to `max(next_txn_id, txn_id + 1)`.
`Durable::commit` maps a validation failure to `InvalidRecord { reason }`; recovery maps it to
`WalCorrupted { file, offset, reason }`.

### Checkpoints and manifest

- **Checkpoint file** `checkpoint-{checkpoint_ts:020}.ckpt`: magic `NXCKP\0\0\x01`, then the
  encoded `DurableState` (`visible_ts` = `checkpoint_ts`, catalog version, `next_txn_id`, and per
  table: definition, `created_at`, `next_sequence`, rows with their original `commit_ts`). The
  PK map is not stored (Q4); it is rebuilt on load. On load, each `next_sequence` is raised to
  at least the highest live sequence + 1 (ADR-0004 defensive check). Loading fails with
  `CheckpointCorrupted` if the decoded `visible_ts` differs from the manifest's `checkpoint_ts`
  or the file name, table ids are not `0..n` in order, a table's `created_at` exceeds
  `visible_ts`, a row's `commit_ts` is not in `(created_at, visible_ts]`, a row fails
  `check_row` or has `partition_id != 0`, or the rebuilt PK map finds a duplicate key.
- **Manifest** `MANIFEST-{n:020}`: magic `NXMAN\0\0\x01`, `n: u64` (must equal the name),
  checkpoint file name (string), `checkpoint_ts`, checkpoint length, checkpoint CRC32C, then a
  CRC32C of everything before it.
- **Checkpointer** (`checkpoint(&mut self, state: &DurableState)`): synchronous, called between
  commits, so the state is exactly at `visible_ts` (ADR-0002's "capture under the commit-section
  lock" is trivially satisfied). A no-op if `visible_ts` equals the current manifest's
  `checkpoint_ts`.
  1. Remove a stale `….ckpt.tmp` if present; write the checkpoint as `….ckpt.tmp`, `sync()`,
     `rename` to the final name, `sync_dir()`.
  2. `n` = the highest number among **all** `MANIFEST-*` names (valid or not) + 1. Write
     `MANIFEST-{n}` (`create`, append, `sync()`), then `sync_dir()`.
  3. Delete older manifests, older checkpoints, and every WAL segment whose successor's
     `first_commit_ts <= checkpoint_ts + 1`; then `sync_dir()`. The last segment is never
     deleted here.

  An error in steps 1–2 returns `Error::Io` and leaves the database usable; the old manifest
  stays valid. If the manifest's `sync()` or the following `sync_dir()` failed, the new
  manifest file is removed (best effort) before returning, so a restart cannot choose a
  manifest whose bytes may not be durable. Step 3 runs only after this process wrote and synced
  the new manifest; its errors are ignored and cleanup repeats at the next checkpoint.
- **Poisoned:** `checkpoint()` returns `Poisoned` once the WAL writer is poisoned.

### Bootstrap

`Durable::create(vfs)`:

- If the directory contains a valid manifest or any WAL segment with a valid frame:
  `DatabaseExists`. Otherwise any files present are leftovers of an interrupted `create`
  (checkpoint `0`, temporary files, header-only segments, torn manifests); they are removed.
- Write `checkpoint-…0.ckpt` (empty state, `visible_ts = 0`) and `MANIFEST-…1` with checkpoint
  steps 1–2, then create `wal-…1.log`, append and sync its header, and `sync_dir()`.

### Recovery

`Durable::open(vfs) -> Result<Durable>`:

1. List files. Choose the highest-numbered manifest whose file is valid. If none is valid: if a
   WAL segment holds a valid frame, `ManifestMissing`; otherwise `NotADatabase`.
2. Read its checkpoint; verify length and CRC (`CheckpointCorrupted` on mismatch); decode.
3. `read_wal(after = checkpoint_ts)`; validate and apply each record (`WalCorrupted` on a
   violation, citing segment and offset).
4. **Re-persist (always).** Write a checkpoint at the recovered `visible_ts` (checkpointer
   steps 1–2; a no-op if it equals the chosen manifest's `checkpoint_ts`). Then remove
   `wal-{visible_ts + 1}` if it exists and create it again: header, `sync()`, `sync_dir()`.
   Replayed WAL bytes, and even the chosen segment files and their directory entries, may be
   readable without being durable (a failed fsync before a restart without an OS crash). The
   checkpoint makes the replayed state durable, and the fresh segment means this process never
   appends to a file it did not create and sync itself. A segment named `wal-{visible_ts + 1}`
   cannot hold a valid frame (it would have been replayed), so removing it loses nothing.
5. **Orphan cleanup** (ADR-0012), only if step 4 wrote and synced a new manifest: run
   checkpointer step 3 for that manifest and delete `*.tmp` files, then `sync_dir()`. Files
   newer than the chosen manifest (a torn newer manifest or the checkpoint it named) are left in
   place and listed in `Durable::recovery_report()`; manifest numbering uses all names, so they
   do not block later checkpoints. If step 4 wrote no manifest, nothing is deleted; cleanup
   waits for the next checkpoint, so recovery never deletes a fallback because of a manifest
   whose durability it has not established.
6. Open a `WalWriter` that appends to the segment created in step 4.

Idempotency: a second `open` without commits replays nothing, its step-4 checkpoint is a no-op,
it re-creates `wal-{visible_ts + 1}` with identical content, and step 5 does nothing. File
names and contents are unchanged.

### Durable facade

```rust
pub struct Durable { /* vfs, state, wal writer, checkpointer, report */ }
pub struct DurableConfig {
    pub segment_size: u64,                 // default 64 MiB (Q2)
    pub phase_probe: Option<PhaseProbe>,   // tests only; None in production
}

/// Shared cell the durable layer updates at each step boundary, so a test can tell which
/// protocol step a halt interrupted.
#[derive(Clone, Default)]
pub struct PhaseProbe(Arc<Mutex<Phase>>);

pub enum Phase {
    Idle, Create, Append, Rollover, CheckpointWrite, ManifestWrite, CheckpointCleanup,
    RecoveryRead, RecoveryRepersist, RecoveryCleanup,
}

impl Durable {
    pub fn create(vfs: Arc<dyn Vfs>, config: DurableConfig) -> Result<Durable>;
    pub fn open(vfs: Arc<dyn Vfs>, config: DurableConfig) -> Result<Durable>;
    pub fn state(&self) -> &DurableState;
    /// Validates the record, appends it durably, then applies it.
    /// The caller assigns `commit_ts = state().visible_ts + 1`.
    pub fn commit(&mut self, record: Record) -> Result<()>;
    pub fn checkpoint(&mut self) -> Result<()>;
    pub fn recovery_report(&self) -> &RecoveryReport;
}
```

`commit` validates first (`InvalidRecord` without writing anything), then appends, then
applies; validation before the append keeps step 4 of ADR-0003 infallible.

### Model accessors (Phase 0 crate, read-only)

The crash harness needs facts the Phase 0 model has but does not expose. Two read-only methods
are added to `Model`; they do not change its semantics:

```rust
/// Versions committed exactly at `ts`, in (TableId, RowId) order; `None` = tombstone.
pub fn writes_at(&self, ts: Timestamp) -> Vec<(TableId, RowId, Option<Row>)>;
/// Each live row at `ts` with the commit_ts of its visible version.
pub fn versions_at(&self, table: TableId, ts: Timestamp) -> Result<Vec<(RowId, Timestamp, Row)>>;
```

## Test plan

| Exit criterion | Tests |
| --- | --- |
| 1, 3 | **Crash harness** (`crates/rizzdb-log/tests/crash.rs`). Per seed: generate a Phase 0 history and execute it on the model. Build the record list: a `CatalogRecord` for `items` at ts 1, then for each `Commit` op that returned `Committed(Some(ts))`, a `CommitRecord` with `txn_id = TxnId(txn + 1)` (the op's transaction number, so aborted and read-only transactions leave gaps) and mutations from `writes_at(ts)`. In half of the seeds a second, always empty table `extra` is created by a `CatalogRecord` inserted at a random durable timestamp `j`; records after it have durable `commit_ts` one higher than the model's and `catalog_version` 2. The harness maps a durable timestamp `d` to the model timestamp `d - [d > j]` (and `d = j` to `j - 1`), and a model `commit_ts` `m` to the durable `m + [m >= j]`. Run on a `SimVfs` with `segment_size` 1 KiB (half the seeds) or 4 KiB, a checkpoint every 1–10 commits (seeded), and a halt at a random step. Halts cover `create`, commits, rollovers, checkpoints and, in cycles after the first, `open` itself. After `crash`, `open` (if the halt was before `create` returned, accept `NotADatabase` followed by `create`, or an empty database). Check: `visible_ts == k` with `last_acknowledged <= k <= last_written`; every table's rows with their (mapped) commit timestamps equal `versions_at(table, model_ts(k))`; the catalog equals the definitions, `created_at` and version given by the catalog records `<= k`; `next_sequence` exceeds every sequence in records `<= k`; `next_txn_id` exceeds every `txn_id` in records `<= k`. Continue from record `k + 1`; 2–3 crash cycles per seed. **Coverage minimums** across 5 000 seeds per `Phase` reported by the probe at the halt (`Create`, `Append`, `Rollover`, `CheckpointWrite`, `ManifestWrite`, `CheckpointCleanup`, `RecoveryRepersist`, `RecoveryCleanup`): initial values set to about 25 % of observed counts and recorded in Implementation notes. |
| 2 | Fault injection: `fail_writes` or `fail_syncs` enabled for exactly one randomly chosen commit or checkpoint and disabled again before the restart. A failed commit returns `CommitOutcomeUnknown`, later `commit` and `checkpoint` return `Poisoned`; a failed checkpoint returns `Io` and the database stays usable. Then **restart without a crash** (`open` on the same `SimVfs`), commit more records, crash, `open`: the state equals the model after `k - 1` or `k` for a failed commit `k`, plus all records acknowledged after the restart; for a failed checkpoint, the state includes every acknowledged commit. This exercises the re-persist step against lost-but-readable bytes. Unit test: `TransactionTooLarge` writes nothing and does not poison. |
| 4 | After each successful recovery in the crash harness: `open` again on the same `SimVfs`; state, file names and file contents are unchanged. |
| 5 | Corruption tests: flip one byte in a frame of a non-last segment that must be replayed → `WalCorrupted`; flip a byte in the last segment before a valid frame → `WalCorrupted`; zero-filled and truncated tails → torn, recovered; remove a middle segment → `WalCorrupted`; corrupt the checkpoint → `CheckpointCorrupted`; a record with a wrong `catalog_version` → `WalCorrupted`; newest manifest torn → previous manifest used, newer files reported and later checkpoints still work; only WAL files with frames, no manifest → `ManifestMissing`; empty directory → `NotADatabase`; bootstrap leftovers → `open` is `NotADatabase`, `create` succeeds. Decoder fuzz property: arbitrary bytes and single-byte mutations of valid encodings never panic. |
| 6 | Proptest round trip for every codec type (values incl. NaN/-0.0/JSON, rows, table defs, both record kinds, `DurableState`), plus determinism (encode twice → equal bytes). `SimVfs` unit tests for each of its rules 1–6. WAL unit tests: rollover, oversized frame in an empty segment, skipping pre-checkpoint segments without reading them. |

## Open questions

None. Resolved on 2026-10-31:

1. **Codec:** the hand-written binary codec described above.
2. **Segment size:** 64 MiB default; tests use 1 KiB and 4 KiB.
3. **Nightly simulation job:** not now. The crash harness runs only in the regular CI test
   suite; a scheduled long run can be added later.
4. **PK map in checkpoints:** not stored; rebuilt from rows on load (ADR-0002 edited).

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-1/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | `rizzdb-log` crate, new errors, `Vfs`, `StdVfs`, `SimVfs` | `SimVfs` unit tests for rules 1–6; `StdVfs` smoke test in a temp dir | — | Implemented, agent-reviewed | 675cea2 |
| 2 | Records and codec | Round-trip and determinism proptests; decoder never panics on arbitrary or mutated input | 1 | Implemented, agent-reviewed | da1c9a0 |
| 3 | WAL writer and reader | Rollover with dir sync; oversized frames; frame validation; skipping; tail and contiguity rules; poisoning | 2 | Implemented, agent-reviewed | 093d355 |
| 4 | `DurableState`, checkpoint and manifest formats, checkpointer, bootstrap | Validate/apply rules tested; checkpoint ordering, numbering and no-op tested on `SimVfs` | 3 | Implemented, agent-reviewed | 5658753 |
| 5 | Recovery (incl. re-persist and orphan cleanup), `Durable` facade, model accessors | Corruption tests (criterion 5); idempotency | 4 | Implemented, agent-reviewed | 6db687d |
| 6 | Crash harness, fault-injection test | Exit criteria 1–4 with coverage minimums | 5 | Implemented, agent-reviewed | 835f540 |

## Implementation notes

- **Crash-harness coverage (item 6).** Halts observed over 5 000 seeds on 2026-11-01, by the
  phase the probe reported: `Create` 96 (bootstrap's own checkpoint counts as `Create`),
  `Append` 267, `Rollover` 16, `CheckpointWrite` 105, `ManifestWrite` 74, `CheckpointCleanup`
  134, `RecoveryRead` 1 043, `RecoveryRepersist` 1 396, `RecoveryCleanup` 543. The minimums are
  about 25 % of these. Each cycle opens the crashed directory directly (with the halt armed),
  so halts also land in recovery steps 4–5. After each crash, an identical crash copy is
  recovered cleanly and checked for bounds, model equality and idempotency (full state and
  file contents). Any failure that is not the armed halt fails the test. The harness runs in
  about 10 s in a debug build.
- **Embedded frame in a torn tail (known limitation).** The in-flight frame's payload carries
  user data. If a crash destroys that frame's header and its payload happens to contain a
  complete valid frame for the same timestamp (CRC included), the reader sees "a valid frame
  after an invalid one" and reports `WalCorrupted`, so the database does not open although
  nothing acknowledged is damaged. Random data hits this with negligible probability; crafted
  `Text` can trigger it on purpose. Test:
  `wal::tests::embedded_frame_in_torn_tail_is_reported_as_corruption`. Masking payloads with a
  per-database keystream would close it. **Decided 2026-11-01: accepted for P0**; payload
  masking is a P1 item, designed together with persisted representations (both change the WAL
  format).
- **`halt_after(n)`** is relative: it lets `n` more calls succeed from the moment it is called.
- **Decoder allocation** is linear in the input but amplified (about 24 bytes of `Value` per
  1-byte NULL), so a 16 MiB payload can allocate a few hundred MiB. Accepted for P0.
- **Rollover header `sync()`** is kept as specified, although the following frame's `sync()`
  would also persist it.
- **Phase probe.** A phase is recorded when its step starts and kept until the next step
  starts; the harness reads the probe right after the call in which the halt first occurred.
- **Fault injection (item 6).** 1 000 seeds; the fault is one of `fail_writes(1.0)`,
  `fail_syncs(1.0)` or `fail_syncs_matching("MANIFEST-")` (a `SimVfs` test helper), armed for
  one commit or checkpoint and cleared with `clear_faults()` before the restart.

- **Lost last segment (criterion 5).** If the newest WAL segment disappears entirely (for
  example deleted by an operator), recovery cannot tell, because nothing records the last
  durable `commit_ts`. Accepted for P0: the protocol itself never loses a segment whose records
  were acknowledged, since a segment's directory entry is synced before any frame in it is
  acknowledged.

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| spec | agent round 1 | H1 recovery builds on readable-but-not-durable bytes after a failed fsync; later acknowledged commits can be lost | SimVfs rule 3 (lost bytes); recovery re-persists replayed records with a checkpoint and a fresh segment; criterion 2 test restarts without a crash |
| spec | agent round 1 | H2 oracle cannot see commit timestamps; value diff misses identical updates; no `TxnId` source | Model accessors `writes_at`/`versions_at`; non-empty mutations; `TxnId` from the op's transaction number |
| spec | agent round 1 | M1 leftover files block later checkpoints; checkpoint without commits overwrites the live file | Manifest numbering over all names; stale `.tmp` removed; no-op checkpoint; deterministic codec |
| spec | agent round 1 | M2 oversized frame in an empty segment poisons forever | Empty segments are never rolled over; unit test |
| spec | agent round 1 | M3 crash during bootstrap leaves an unusable directory | `create` removes bootstrap leftovers; `open` reports `NotADatabase` unless a valid frame exists; harness rule |
| spec | agent round 1 | M4 SimVfs model underspecified | Six explicit rules (inodes, content, failed sync, crash, faults, halt) with unit tests |
| spec | agent round 1 | M5 crash points not guaranteed to be covered | Halt categories with coverage minimums; halts during `open`; second table mid-history |
| spec | agent round 1 | M6 inconsistent WAL deletion rule; reader validates segments it will delete | One successor-header rule everywhere; reader skips covered segments without reading; truncation removed |
| spec | agent round 1 | M7 PK uniqueness needs an index; check order and error unspecified | Derived PK map; uniqueness after the whole record; `InvalidRecord` |
| spec | agent round 1 | L1 checkpoint while poisoned | Returns `Poisoned` |
| spec | agent round 1 | L2 missing last segment undetectable | Criterion reworded; limitation recorded in Implementation notes |
| spec | agent round 1 | L3 tail scan cost | Cheap pre-filter before CRC |
| spec | agent round 1 | L4 encodings unspecified | Tags, manifest strings and `n`, canonical floats pinned |
| spec | agent round 1 | L5 ADR-0004 drift | `partition_id == 0` checked; defensive high-water rule on load |
| spec | agent round 1 | L6 criterion 2 oracle circular | Model state after `k - 1` or `k` |
| spec | agent round 2 | H1 halt after bootstrap's manifest leaves `open` without a segment | Recovery always creates `wal-{visible_ts+1}`; criterion 1 accepts an empty database after a halted `create` |
| spec | agent round 2 | H2 `open` appends to a segment from an earlier process whose bytes or entry may not be durable | Step 4 always re-creates the next segment; never append to a file this process did not create |
| spec | agent round 2 | H3 restart can choose a manifest with lost bytes and then delete the durable fallback | Cleanup only after this process wrote and synced a manifest; failed manifest sync removes the file; checkpoint faults in criterion-2 test |
| spec | agent round 2 | M1 "chosen" manifest in cleanup ambiguous | Cleanup tied to the manifest written in step 4 |
| spec | agent round 2 | M2 tail pre-filter could hide corruption | Filter only on `len`, version, kind and `commit_ts > prev`; any later valid frame is corruption |
| spec | agent round 2 | M3 oracle ignores the mid-history table | Timestamp mapping, empty second table, expected catalog from records |
| spec | agent round 2 | M4 lost-byte and crash-length rules ambiguous; no mid-frame cuts | Lost bytes zeroed in place; lengths at sector boundaries; inode replacement rule |
| spec | agent round 2 | L coverage categories ill-defined | `PhaseProbe` set by the implementation at step boundaries |
| spec | agent round 2 | L first-segment header rule; checkpoint load validation; `next_txn_id` start; fault toggling; segment sizes; deleted `RowId`s | All stated in the spec |
| spec | agent round 2 | L plan and ADR-0011 still mention truncation | Plan Phase 1 bullet and ADR-0011 updated |
| 1–3 | agent code review | M1 torn last header skipped the contiguity check, hiding a missing segment | Name contiguity checked before accepting a torn header; unit test |
| 1–3 | agent code review | M2 torn frame embedding a valid frame makes the database unopenable | Accepted for P0 (2026-11-01) with a deterministic test; payload masking moved to P1 |
| 1–3 | agent code review | M3 per-sector mixing untested | Test that a zero sector precedes a data sector for some seed |
| 1–3 | agent code review | L1 underflow on segment 0 | Segment 0 is corruption; saturating arithmetic |
| 1–3 | agent code review | L2 `Writer::len` could panic | Saturates; oversized records rejected before writing |
| 1–3 | agent code review | L3 rename replayed by name | Rename moves only the renamed file object; test |
| 1–3 | agent code review | L4–L6 halt semantics, allocation bound, header sync | Recorded in Implementation notes |
| 1–3 | agent code review | Survivors M16/17, M19, M20, M30, M38 and missing tests (golden bytes, NaN, frame validation, write/rollover poisoning) | Tests added for each |
| 4–6 | agent code review | 1 harness accepted errors not caused by the halt | Every failure must be the halt (`Io` / `CommitOutcomeUnknown`); a cycle without a halt must commit everything |
| 4–6 | agent code review | 2 no test for "cleanup only after own synced manifest" | `recovery_does_not_clean_up_after_an_unsynced_manifest` |
| 4–6 | agent code review | 3 checkpoint CRC untested for corruption that decodes | Text-byte flip and truncation tests |
| 4–6 | agent code review | 4 bootstrap `DatabaseExists` on WAL frames untested | `create_refuses_a_directory_with_data` |
| 4–6 | agent code review | 5–7 load rules, in-segment density, `.tmp` cleanup untested | Tests added |
| 4–6 | agent code review | 8 bootstrap would erase a checkpoint above 0; missing checkpoint gave `Io` | Such a checkpoint marks the directory as a database (`DatabaseExists` / `ManifestMissing`); missing checkpoint is `CheckpointCorrupted` |
| 4–6 | agent code review | 9 oracle and fault-test gaps | Table definitions compared; idempotency after every recovery with full state; fault test also crashes without a restart; 2–3 cycles; bootstrap phases counted as `Create` |

## Retro

- The phase probe (which step a halt landed in) made crash coverage measurable; every later crash harness reused it. Build observability into simulation harnesses from the start.
- The embedded-frame limitation was found by reasoning, not by the harness. Known-limitation tests (asserting today's behavior) kept it visible; payload masking stays a P1 item.
- Fault injection with targeted helpers (`fail_syncs_matching`) found more than uniform random faults; prefer targeted faults for every new file type.
