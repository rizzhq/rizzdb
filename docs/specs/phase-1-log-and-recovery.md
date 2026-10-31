# Phase 1 — Logical log and recovery (M1)

- **Status:** Draft
- **Plan section:** [`docs/prototype-plan.md` → Phase 1](../prototype-plan.md#phase-1--m1-logical-log-and-recovery-2-weeks)
- **ADRs accepted with this spec:** 0001 (in-memory authoritative state), 0002 (logical WAL,
  checkpoints), 0011 (Vfs and simulation; the `Executor` part is implemented in Phase 2),
  0012 (catalog, DDL, manifest).
- **Rules relied on from ADRs accepted in later phases** (quoted; if they change, this spec is
  revisited):
  - ADR 0003: commits are serialized; `commit_ts = last_commit_ts + 1`; a commit is published
    only after its WAL record is durable; if the WAL write or fsync fails, the call returns
    `CommitOutcomeUnknown` and the engine enters a read-only poisoned state that only a restart
    clears.
  - ADR 0006: after recovery, the GC horizon equals `visible_ts`; no older snapshots exist.

## Goal and exit criteria

Phase 1 makes committed state durable and recoverable. It builds the I/O seam (`Vfs`), a
simulated filesystem that models crashes, the WAL, checkpoints, manifests and recovery. There
are no concurrent transactions yet (Phase 2): the durable layer receives already-validated
commits in order.

Exit criteria:

1. **Crash safety.** For random histories and a crash at a random I/O step (including torn
   writes, lost unsynced data and lost directory operations), recovery succeeds and the
   recovered state equals the reference model's state after commit `k`, for some `k` with
   `last_acknowledged <= k <= last_written`. Checked for at least 5 000 seeded runs in CI.
2. **Failure semantics.** An injected write or fsync error makes `commit` return
   `CommitOutcomeUnknown` and poisons the database; later commits fail with `Poisoned`; after
   recovery the commit is either fully present or fully absent.
3. **Identity.** No `RowId` sequence or `TxnId` that appears in a durable record is reused
   after any number of crash/recover cycles.
4. **Idempotent recovery.** Recovering a recovered database without new commits yields the same
   state and the same files.
5. **Corruption is detected, never silently skipped.** A flipped byte in a non-tail WAL record,
   a missing WAL segment, a checkpoint whose CRC does not match, or a record referencing an
   unknown catalog version makes recovery fail with a corruption error. No input bytes make the
   decoders panic.
6. Codec round-trip property tests pass; CI runs a scheduled long simulation job.

## Scope

**In scope:** new crate `nexdb-log` with `Vfs`, `StdVfs`, `SimVfs`, record types and codec,
WAL writer and reader, durable state, checkpoints, manifests, bootstrap, recovery and orphan
cleanup; the `Durable` facade that later phases build on; the crash-recovery test harness
driven by the Phase 0 model.

**Out of scope:** transactions, conflict detection, snapshots and pins (Phase 2); the
commit stream to secondary representations (Phase 4); group commit; DDL other than
`create_table`; background or concurrent checkpointing (P0 checkpoints are synchronous and
called explicitly); the `Executor` trait (Phase 2).

## References studied

- `refs/leveldb/doc/log_format.md`, `refs/leveldb/db/log_reader.cc`: CRC over type and data,
  zero-filled trailers skipped. NexDB uses one frame per record (no 32 KB block fragmentation),
  because records are bounded at 16 MiB and simplicity matters more than block alignment.
- `refs/leveldb/db/version_set.cc`, `db_impl.cc` (`RemoveObsoleteFiles`): manifest as the
  single list of live files; obsolete files deleted only after the new manifest is durable.
- `refs/sqlite/src/wal.c`: a per-file header and salt values reject frames left over from an
  earlier generation of the file. NexDB never reuses a segment file, but each segment gets a
  header with its `first_commit_ts`, which serves the same purpose and is checked against the
  file name.
- `refs/sqlite/src/test_vfs.c`, `refs/tigerbeetle/src/testing/storage.zig`: fault-injecting
  storage; TigerBeetle's per-sector fault model informed `SimVfs` crash behavior.

## Design

### Crate layout

```text
crates/nexdb-log/src/
├── lib.rs          # re-exports, Durable facade
├── vfs.rs          # Vfs, VfsFile traits; StdVfs
├── sim.rs          # SimVfs (public: later phases' tests use it)
├── codec.rs        # binary encoding of values, rows, schema, records
├── record.rs       # CommitRecord, CatalogRecord, RowMutation, CatalogChange
├── wal.rs          # segment writer and reader
├── state.rs        # DurableState: catalog + latest rows + counters
├── checkpoint.rs   # checkpoint file format, manifest format, checkpointer
└── recovery.rs     # recovery and orphan cleanup
```

Dependencies: `nexdb-core`, `crc32c`, `thiserror`, `rand`, `rand_chacha` (for `SimVfs`).

### Errors (added to `nexdb_core::Error`)

```rust
CommitOutcomeUnknown,                  // WAL write or fsync failed; the commit may or may not be durable
Poisoned,                              // a previous CommitOutcomeUnknown; restart required
TransactionTooLarge { size: usize },   // encoded record > 16 MiB
Io { op: &'static str, file: String, message: String },
WalCorrupted { file: String, offset: u64, reason: String },
CheckpointCorrupted { file: String, reason: String },
ManifestMissing,                       // directory has WAL or checkpoint files but no valid manifest
NotADatabase,                          // open() on an empty directory
DatabaseExists,                        // create() on a non-empty directory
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
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize>;
    fn read_all(&self) -> Result<Vec<u8>>;
    fn append(&mut self, data: &[u8]) -> Result<()>;
    fn truncate(&mut self, len: u64) -> Result<()>;
    fn sync(&mut self) -> Result<()>;
}
```

- `StdVfs` wraps a real directory. It is the only code allowed to use `std::fs`, with a
  file-level `#[allow(clippy::disallowed_methods)]` and a comment citing ADR 0011.
  `sync_dir` opens the directory and calls `sync_all`.
- Errors map to `Error::Io`.

### SimVfs

In-memory, deterministic (seeded), shareable (`Clone` = same underlying state). Models a
conservative POSIX filesystem (ADR 0011):

- Each file has **current** content and **durable** content. `sync()` on a file makes its
  current content durable. Content changes (`append`, `truncate`) are never durable without it.
- The directory has **current** entries and **durable** entries. `create`, `remove` and
  `rename` change current entries; `sync_dir()` makes the current entries durable. A file's
  content can be durable while its directory entry is not.
- **Crash** (`crash(&self, seed) -> SimVfs`) returns a new filesystem built from what might
  have survived:
  - Pending directory operations since the last `sync_dir` survive independently with
    probability 1/2 each, applied in their original order; an operation whose source no longer
    exists is skipped.
  - For each surviving file, its length is chosen uniformly from {durable length, current
    length}. Each 512-byte sector where durable and current content differ takes the durable
    or the current version with probability 1/2 each; bytes beyond the durable content that
    come from neither are zero. This models torn writes, lost unsynced appends and zero-filled
    tails.
- **Fault injection:** `SimVfs::fail_writes(p)` and `fail_syncs(p)` make `append` and `sync`
  return `Error::Io` with probability `p` (seeded). A failed `append` may have written a random
  prefix of the data to current content.
- **Halt:** `halt()` makes every later operation on this instance return
  `Error::Io { message: "halted" }`; used to stop a workload at a chosen step before `crash`.
- **Operation counter:** `ops()` returns the number of I/O operations so far, so a test can
  halt at step `n` (`halt_after(n)`).

### Records and codec

```rust
pub enum Record { Commit(CommitRecord), Catalog(CatalogRecord) }

pub struct CommitRecord {
    pub commit_ts: Timestamp,
    pub txn_id: TxnId,
    pub catalog_version: CatalogVersion,   // current at commit_ts (ADR 0002)
    pub mutations: Vec<RowMutation>,       // sorted by (table, row_id), at most one per row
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

The codec is hand-written (Q1), little-endian, with no padding:

- Integers: fixed width (`u8`, `u32`, `u64`, `i64`); `f64` as its bits; lengths as `u32`.
- Strings and JSON: `u32` byte length + UTF-8 bytes (JSON stored as its normalized text and
  re-parsed on decode, which must reproduce the same text).
- `Value`: one tag byte (`0` Null, `1` Bool, `2` Int64, `3` Float64, `4` Text, `5` Json) +
  payload.
- `Row`: `u32` count + values. `TableDef`: id, name, column count, columns
  (name, type tag, nullable), primary key.
- Record payload: `format_version: u8` (= 1), `kind: u8` (1 Commit, 2 Catalog), fields in
  declaration order.
- Decoding is total: every malformed input returns an error (truncation, bad tag, invalid
  UTF-8, invalid JSON, trailing bytes, counts larger than the remaining input). It never panics
  and never allocates more than the input length allows.

### WAL

- **Segment file** `wal-{first_commit_ts:020}.log` (zero-padded so names sort numerically).
  Header (16 bytes): magic `NXWAL\0\0\x01` (8 bytes, last byte = segment format version) +
  `first_commit_ts: u64`. The header must match the name.
- **Frame:** `len: u32 | crc32c: u32 | payload`, CRC over the 4 `len` bytes then the payload
  (ADR 0002). A frame is invalid if `len == 0`, `len > 16 MiB`, it extends past the end of the
  file, the CRC does not match, or the payload does not decode.
- **Writer** (`WalWriter`):
  - `append(&Record) -> Result<()>`: encode; reject > 16 MiB with `TransactionTooLarge`
    (nothing written, not poisoned); if the current segment would exceed `segment_size`
    (Q2) after this frame, roll over first; append the frame; `sync()`; return `Ok` only after
    the sync succeeded.
  - **Rollover:** `create` the new segment, append and sync its header, then `sync_dir()`,
    before appending the first frame to it.
  - Any I/O error inside `append` (including rollover) poisons the writer and returns
    `CommitOutcomeUnknown`. A poisoned writer returns `Poisoned` for every call.
- **Reader** (`read_wal(vfs, after: Timestamp) -> Result<WalScan>`): lists `wal-*.log` in name
  order, checks each header, and yields records with `commit_ts > after`.
  - **Contiguity:** the first yielded record has `commit_ts == after + 1` and each next one
    `prev + 1`, across segments. A segment whose header `first_commit_ts` is not exactly
    `prev + 1` of the previous segment's last record (or `<= after + 1` for the first segment
    that contains yielded records) is `WalCorrupted`.
  - **Tail:** at the first invalid frame in the **last** segment: if every following byte offset
    holds no valid frame (zero bytes included), the tail is torn: `WalScan` reports
    `truncate_at = (segment, offset)`. Otherwise, or if the invalid frame is in a non-last
    segment, the result is `WalCorrupted`.
  - A last segment whose header itself is torn (file shorter than 16 bytes or header invalid
    and no valid frames after it) is treated as an empty torn segment: recovery removes it.

### Durable state

`DurableState` is the Phase 1 stand-in for the authoritative store (ADR 0001); Phase 2/3
replace its row storage with version chains.

```rust
pub struct DurableState {
    pub visible_ts: Timestamp,
    pub catalog_version: CatalogVersion,
    pub tables: BTreeMap<TableId, TableState>,
    pub next_txn_id: TxnId,
}
pub struct TableState {
    pub def: TableDef,
    pub created_at: Timestamp,
    pub next_sequence: u64,                                // partition 0
    pub rows: BTreeMap<RowId, (Timestamp, Row)>,           // latest version with its commit_ts
}
impl DurableState {
    pub fn apply(&mut self, record: &Record) -> Result<()>;
}
```

`apply` checks, and returns `WalCorrupted` (during recovery) on violation: `commit_ts ==
visible_ts + 1`; for a commit, `catalog_version` equals the current one; every table exists;
every `Put` row passes `check_row`; a `Put` to an existing row keeps its primary key; a
`Put` that creates a row does not create a duplicate primary key; a `Delete` targets an
existing row; mutations are sorted by `(table, row_id)` with at most one per row; a
`CatalogRecord` has `catalog_version == current + 1` and a new table id and name. Sequences of
new rows are not checked against `next_sequence`, because aborted inserts leave gaps. It advances
`next_sequence` to `max(next_sequence, sequence + 1)` and `next_txn_id` to
`max(next_txn_id, txn_id + 1)`.

The primary-key map is **not** stored in checkpoints (Q4): it is derived from `rows` when
needed. Phase 1 does not need it.

### Checkpoints and manifest

- **Checkpoint file** `checkpoint-{checkpoint_ts:020}.ckpt`: magic `NXCKP\0\0\x01`, then the
  encoded `DurableState` (catalog with each table's `created_at`, `catalog_version`,
  `visible_ts` = `checkpoint_ts`, `next_txn_id`, per table `next_sequence` and rows with their
  original `commit_ts`).
- **Manifest** `MANIFEST-{n:020}`: magic `NXMAN\0\0\x01`, `n: u64`, checkpoint file name,
  `checkpoint_ts`, checkpoint length, checkpoint CRC32C, then a CRC32C of everything before it.
- **Checkpointer** (`checkpoint(&mut self, state: &DurableState)`), synchronous, called by
  `Durable::checkpoint()` between commits (so the state is exactly `visible_ts`; ADR 0002's
  "capture under the commit-section lock" is trivially satisfied):
  1. write the checkpoint file as `….ckpt.tmp`, `sync()`, `rename` to the final name,
     `sync_dir()`;
  2. write `MANIFEST-{n+1}` (`create`, append, `sync()`), then `sync_dir()`;
  3. delete older manifests, older checkpoints, and WAL segments whose records are all
     `<= checkpoint_ts` (the next segment's `first_commit_ts <= checkpoint_ts + 1`), then
     `sync_dir()`.
  An error in steps 1–2 returns `Error::Io` and leaves the database usable (the old manifest
  is still valid); an error in step 3 is ignored (cleanup is retried at the next checkpoint or
  recovery).
- **Bootstrap** (`Durable::create(vfs)`): fails with `DatabaseExists` if the directory is not
  empty; writes `checkpoint-…0.ckpt` (empty state, `visible_ts = 0`) and `MANIFEST-…1` with
  the same steps, then creates the first WAL segment `wal-…1.log` with header and
  `sync_dir()`.

### Recovery

`Durable::open(vfs) -> Result<Durable>`:

1. List files. If there are no files: `NotADatabase`. Choose the highest-numbered manifest
   whose file is valid. If none is valid but WAL, checkpoint or manifest files exist:
   `ManifestMissing`.
2. Read its checkpoint; verify length and CRC (`CheckpointCorrupted` on mismatch); decode.
3. `read_wal(after = checkpoint_ts)`; apply each record to the state (`WalCorrupted` on any
   `apply` violation, citing the record's segment and offset).
4. If the scan reported a torn tail: `truncate` that segment at the offset and `sync()` it; if
   the torn segment has no valid frames at all, `remove` it and `sync_dir()`.
5. **Orphan cleanup** (ADR 0012): delete `*.tmp` files, manifests and checkpoints numbered
   lower than the chosen ones, and WAL segments whose records are all `<= checkpoint_ts`;
   then `sync_dir()`. Files **newer** than the chosen manifest (a torn newer manifest or the
   checkpoint it named) are left in place and reported in `Durable::recovery_report()`.
6. Open a `WalWriter` that appends to the last segment, or creates a new segment
   `wal-{visible_ts+1}` if there is none.

Recovery is idempotent: steps 4–5 only remove or shorten data that step 1–3 already ignored.

### Durable facade

```rust
pub struct Durable { /* vfs, state, wal writer, checkpointer, config */ }
pub struct DurableConfig { pub segment_size: u64 }   // default 64 MiB (Q2)

impl Durable {
    pub fn create(vfs: Arc<dyn Vfs>, config: DurableConfig) -> Result<Durable>;
    pub fn open(vfs: Arc<dyn Vfs>, config: DurableConfig) -> Result<Durable>;
    pub fn state(&self) -> &DurableState;
    /// Validates the record against the state, appends it durably, then applies it.
    /// The caller assigns `commit_ts = state().visible_ts + 1`.
    pub fn commit(&mut self, record: Record) -> Result<()>;
    pub fn checkpoint(&mut self) -> Result<()>;
    pub fn recovery_report(&self) -> &RecoveryReport;
}
```

`commit` validates first (the same checks as `apply`; a violation is a caller bug and returns
the error without writing), then `WalWriter::append`, then `apply`. Validation before append
keeps step 4 of ADR 0003 infallible.

## Test plan

| Exit criterion | Tests |
| --- | --- |
| 1, 3 | **Crash harness** (`crates/nexdb-log/tests/crash.rs`). Per seed: generate a Phase 0 history, run it through the model; convert each successful writing commit into a `CommitRecord` by diffing `scan_at(ts - 1)` and `scan_at(ts)` (a changed or new row → `Put`, a vanished row → `Delete`), plus the `CatalogRecord` for `items` at ts 1. Feed the records to `Durable` on a `SimVfs` with a small `segment_size` (4 KiB) and a checkpoint every 1–10 commits (seeded). Halt at a random I/O step, `crash`, `open`. Check: recovered rows (with commit timestamps) equal `scan_at(k)` of the model for some `k` in `[last_acknowledged, last_written]` (`last_written` = last record whose `append` started); `visible_ts == k`; catalog matches; `next_sequence` is greater than every sequence in records `<= k`, and `next_txn_id` likewise. Then continue: append the remaining records from `k + 1`, crash again (2–3 cycles per seed), and re-check. ≥ 5 000 seeds in CI; seeds via `nexdb_model::seed`. |
| 2 | Fault injection: `fail_writes`/`fail_syncs` at random steps; the failing `commit` returns `CommitOutcomeUnknown`, later calls return `Poisoned`; after `crash` + `open`, the record is present iff its complete frame survived. Unit test for `TransactionTooLarge` (nothing written, not poisoned). |
| 4 | After each recovery in the crash harness, `open` again without commits: same state, same file list and file contents. |
| 5 | Corruption tests: flip one byte in a non-last segment record → `WalCorrupted`; flip a byte in the last segment followed by a valid frame → `WalCorrupted`; zero-filled and truncated tails → torn, recovered; delete a middle segment → `WalCorrupted`; corrupt the checkpoint → `CheckpointCorrupted`; a commit with a wrong `catalog_version` → `WalCorrupted`; newest manifest torn → previous manifest used, newer files left in place; only WAL files, no manifest → `ManifestMissing`; empty directory → `NotADatabase`. Decoder fuzz property: arbitrary bytes and single-byte mutations of valid encodings never panic. |
| 6 | Proptest round trip for every codec type (values incl. NaN/-0.0/JSON, rows, table defs, both record kinds). `SimVfs` unit tests: unsynced appends may vanish, synced ones never do; unsynced `create` may vanish; `rename` without `sync_dir` may revert; sector tearing produces only durable/current/zero sectors. Scheduled CI workflow (nightly) runs the crash harness for 30 minutes with random seeds. |

## Open questions

1. **Codec.** Recommendation: the hand-written binary codec above (small, stable, no `serde`
   in the format). Alternative: `serde` derives with `postcard`.
2. **Segment size.** Recommendation: 64 MiB default; tests use 4 KiB to exercise rollover.
3. **Nightly simulation job.** Recommendation: a scheduled GitHub Actions workflow running the
   crash harness for 30 minutes each night, opening an issue on failure is out of scope (the
   failed run is visible in Actions).
4. **PK map in checkpoints.** Recommendation: not stored; derived from rows. This changes ADR
   0002's checkpoint contents list before it is accepted.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-1/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | `nexdb-log` crate, new errors, `Vfs`, `StdVfs`, `SimVfs` (crash, faults, halt) | `SimVfs` unit tests from the test plan; `StdVfs` smoke test in a temp dir | — | Pending | |
| 2 | Records and codec | Round-trip proptests; decoder never panics on arbitrary or mutated input | 1 | Pending | |
| 3 | WAL writer and reader | Rollover with dir sync; frame validation; tail and contiguity rules; poisoning; unit tests | 2 | Pending | |
| 4 | `DurableState`, checkpoint and manifest formats, checkpointer, bootstrap | Apply rules tested; checkpoint ordering tested on `SimVfs` | 3 | Pending | |
| 5 | Recovery, orphan cleanup, `Durable` facade | Corruption tests (criterion 5); idempotency | 4 | Pending | |
| 6 | Crash harness, fault-injection test, nightly workflow | Exit criteria 1–4 | 5 | Pending | |

## Implementation notes

Clarifications made during implementation (added by implementation commits).

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| | | | |

## Retro

Filled in at phase close.
