# Phase 13a — Manifest v2, components and recovery v2

- **Status:** Implemented (2026-11-03; approved 2026-11-03, agent judgment; P1 delegated by the user 2026-11-02)
- **Plan section:** [P1 plan](../p1-plan.md), Phase 13 (first half; the LSM row store is
  [Phase 13b](phase-13b-lsm-row-store.md)); P1 exit criteria 1 and 8 (crash loop and no
  regression with the reference authority), groundwork for 2 and 6
- **ADRs:** 0018 (manifest part; accepted with this spec, amendments below), 0012 and 0002
  (amended through 0018); relies on 0013 (authority trait), 0017 and 0019 as amended by
  Phase 10, 0016 as amended by Phase 11 (quoted where used), 0014 (quoted: the LSM table
  component whose manifest entry this spec defines)
- **RFC:** [0001](../rfcs/0001-storage-engine.md) section 8.6
- **Inputs:** specs of Phases 8–11 (authority trait, `DurableMeta`, `Checkpointer::write_from`,
  shadow validator, chunked reads, incremental GC); [Phase 10 results](../experiments/phase-10-results.md);
  [Phase 11 results](../experiments/phase-11-results.md); `crates/rizzdb-log` (`checkpoint.rs`,
  `recovery.rs`, `wal.rs`, `meta.rs`, `state.rs`, `vfs.rs`, `sim.rs`) and `crates/rizzdb-txn`
  (`lib.rs` open and checkpoint paths, `authority.rs`, `reference.rs`, `columnar.rs`)
- **Size:** L (Phase 13 is XL; split decision below)

## Split of Phase 13 (decided by agent judgment, P1 delegated by the user, 2026-11-02)

Phase 13 is split into **13a** (this spec: manifest v2, per-table components, recovery v2, the
P0 upgrade path, orphan cleanup by file id, with the reference authority) and **13b** (the LSM
row-primary store as a second component kind). Reasons:

- 13a changes every durable format but the WAL, and its correctness can be shown with the
  reference authority alone (crash loop, process-kill test, upgrade tests). 13b adds a
  component kind and a storage engine on top. Mixing both would put two new failure models
  (component recovery and LSM files) into one crash-test campaign, and a red crash loop would
  not say which one broke.
- 13a's exit criteria are checkable without any LSM code; 13b starts from a green crash loop.
- The risk of a split, a manifest format that 13b has to change, is removed by defining the
  **LSM table entry here** (byte layout below) and testing its codec in 13a. 13b adds no
  manifest kind.

Each half has its own exit criteria, work items (trailers `Work-Item: phase-13a/<#>` and
`phase-13b/<#>`) and status. 13b's crate-local items (run format, Bloom filter, block cache)
may start once item 13a/1 is `Reviewed`; its engine items start after 13a is `Implemented`.

## Goal and exit criteria

The single P0 checkpoint becomes a **manifest of components**, each with its own files and
`replay_from`; recovery replays the WAL from the oldest component's point into the components
that need each record; P0 databases open and upgrade; unreferenced files are found by file id.
Checkpoint I/O follows changed tables, not the database.

1. **Manifest v2.** `create` writes `MANIFEST-1` in format 2 (an empty system component, no
   tables). Every manifest written afterwards is format 2. The codec round-trips every entry
   kind, including the LSM table entry of 13b and `rebuild-required` derived entries; every
   truncation and every single-bit flip of a manifest is rejected (`decode → None`), and
   structural violations listed under "Manifest decode rules" are rejected with the rule named.
2. **Per-table components.** A checkpoint writes one system file and one full-state file per
   table **changed** since its component's `replay_from`; an unchanged table keeps its file and
   its entry's `replay_from` is raised to the checkpoint timestamp ("carried forward"). Tested:
   two tables, one idle across 10 checkpoints: its file id never changes, its `replay_from`
   follows the checkpoints, and bytes written per checkpoint are those of the changed table and
   the system file only.
3. **Recovery v2.** Recovery loads the newest valid manifest, recovers the system component and
   every table component from its files, and replays the WAL from `min replay_from + 1`,
   contiguous, applying each record only to the components whose `replay_from` is below it.
   Proven by a test matrix that crashes with components at every mix of points (system ahead
   of tables, tables at different points, a table created after the last checkpoint, an idle
   carried-forward table, a torn tail), each recovering to the model state at the recovered
   `visible_ts`.
4. **Row-level validation without a full state.** Every replayed mutation is checked against
   the recovering authority at `commit_ts − 1` (delete of a missing row, changed primary key,
   duplicate primary key) and a catalog record or `catalog_version` against the catalog
   history. A violation fails recovery with `WalCorrupted` naming the commit timestamp, record
   kind, table, `RowId`, key and rule (as Phase 10), unless the operator option below is set.
5. **Operator option** (ADR-0017 amendment 8 follow-up). With
   `DurableConfig::invalid_record = InvalidRecordPolicy::StopBefore`, recovery stops before the
   first record that fails validation, recovers the state at `commit_ts − 1`, reports the loss
   (`RecoveryReport::truncated`: first and last lost timestamp, records lost, the record and the
   rule), re-persists, and moves the WAL suffix aside (`lost-<first_lost>-<segment_ts>-<k>.wal`, never read again).
   A crash at every operation of this path recovers to the same truncated state under
   `StopBefore`; under `Fail` it either fails with the same `WalCorrupted` (the bad record's
   segment not yet moved aside) or opens the truncated state (already moved), and the loss is
   reported from the durable `lost-<first_lost>-<k>.report` side file in both cases. The default is
   `Fail`.
6. **P0 upgrade.** A database with a format 1 manifest (P0 and Phases 9–12) and WAL format 1 or
   2 opens with the same state as before, writes a format 2 manifest at recovery, and deletes the
   P0 checkpoint and manifest after that manifest is durable. A `SimVfs` crash at every operation
   of the upgrade reopens to the same state, still format 1 or already format 2.
7. **Orphan cleanup by `next_file_id`.** After a `SimVfs` crash at any operation of a checkpoint,
   a lease extension or an upgrade, a second recovery leaves exactly: the files the chosen
   manifest references, that manifest, and the WAL segments it still needs (checked by listing
   the directory). Files with ids at or above `next_file_id` are reported and left; when a
   manifest numbered above the chosen one exists, recovery deletes no orphan (reported) and the
   next recovery does.
8. **WAL retention.** A segment is deleted only when every component's `replay_from` is at or
   past its last record (unit test with components at different points; ADR-0018).
9. **Bounded checkpoint memory.** Writing a full-state file buffers at most one chunk of rows
   and 1 MiB of encoded bytes (`CheckpointStats::max_buffered`, asserted in a 100 000-row test),
   so the Phase 10 "file assembled in memory" restriction ends.
10. The crash loop (20/20, with the interleaving hook) and the process-kill test (20/20) pass
    with the reference authority; every existing test passes in what it asserts (P1 exit
    criterion 8); the 10-minute correctness run shows 0 divergences.

## Scope

**In:** file ids, the id lease and id-named data files with a common envelope; manifest format
2 and its decode rules; the system component (catalog history, `next_txn_id`); the full-state
table component (reference and columnar test authorities); the LSM table entry and derived
entries as formats; `rebuild-required` derived entries; the checkpointer v2 (installs, lease,
cleanup, retire queue); recovery v2 (plan, streaming replay, catalog-history checks, row-level
validation through the authority, the operator option, re-persist, finish); the P0 upgrade;
the authority trait's durability methods; the split of the checkpoint mutex; crash tests.

**Out:**

- The LSM store (13b), including its files, flushes and compactions. 13a's authorities are the
  reference and the columnar test authority, both full-state components.
- Persisted projections and indexes and WAL retention for them (Phase 14). In Phase 13 every
  derived representation is listed as `rebuild-required` and rebuilt after recovery through the
  Phase 11 handover, as today.
- A persisted `storage` table option: 13b records the storage kind in `CreateTable` with
  `kind_version` 2 (review 13b-3.3); 13a writes `kind_version` 1 records, which mean the reference
  authority.
- Checkpoint frequency by WAL volume (13b's storage task); `Engine::checkpoint()` stays
  caller-driven in 13a.
- Group commit (off; Phase 10 outcome, decided on the user's host).

## References studied

- LevelDB `doc/impl.md` (manifest and `CURRENT`, file numbers), `db/version_set.cc`
  (`VersionSet::Recover`, `next_file_number_`), `db/db_impl.cc` (`RemoveObsoleteFiles`: live
  files are the union of every live version plus `pending_outputs_`; deletion by number). RizzDB
  keeps full-snapshot manifests (ADR-0012's new file per manifest) and replaces
  `pending_outputs_` by an id lease recorded in the manifest, so recovery can tell orphans by id
  alone.
- TigerBeetle `src/vsr/superblock.zig` (copies, sequence numbers, a torn newest copy falls back
  to the previous one): the fallback rule RizzDB already has for `MANIFEST-n`.
- PostgreSQL `access/transam/xlogrecovery.c` (`recovery_target_*`, stop before a target record,
  promote with the rest archived): the shape of the operator option (stop before, keep the rest
  aside, never replay it again).
- DuckDB `storage/checkpoint_manager.cpp` (per-table checkpoint writers, unchanged row groups
  reused by pointer): carrying an unchanged table's file forward.

## Design

### Overview

| Component | Files | `replay_from` | Written by | Recovered by |
| --- | --- | --- | --- | --- |
| System | one `<id>.sys` | the checkpoint timestamp `C` of the last `Engine::checkpoint()` | every checkpoint | `rizzdb-log` (catalog history, `next_txn_id`) |
| Table, full-state (kind 2) | one `<id>.tbl` | `C` of the checkpoint that wrote or carried it | a checkpoint, if changed since `replay_from`; else carried | the authority factory: rows streamed into the reference or columnar test authority |
| Table, LSM (kind 3) | `<id>.run` files (13b) | the last flushed freeze point | 13b flushes, compactions, checkpoints | 13b |
| Derived (kind 4) | none in Phase 13 | none (`rebuild-required`) | every checkpoint, one per projection and index of the catalog | the Phase 11 handover (rebuilt) |

Records reach a component only if their `commit_ts` is above its `replay_from`. WAL retention
is the minimum `replay_from` over the system and table components; derived `rebuild-required`
entries never hold the WAL (ADR-0018).

### File ids and id-named files

```rust
// rizzdb_log::files
/// A data file's identity; the file is named `<id:020>.<ext>`. Ids are never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(pub u64);
pub enum FileKind { System, Table, Run }            // extensions "sys", "tbl", "run"
pub fn file_name(id: FileId, kind: FileKind) -> String;
pub fn parse_file_name(name: &str) -> Option<(FileId, FileKind)>;   // 20 digits, '.', known ext
/// What a manifest records about a file: enough to detect a missing, truncated or replaced file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileRef { pub id: FileId, pub len: u64, pub footer_crc: u32 }
pub const FILE_ID_LEASE: u64 = 1_024;
```

- **Written in place.** An id-named file is created under its final name, appended, synced with
  `sync()` (it is new: metadata included), and the directory is synced once before the manifest
  that references it is written. No `.tmp` and rename: until a manifest references it, the file
  is an orphan by definition, so a crash at any point leaves it unreferenced.
- **Id lease** (amends ADR-0018's orphan rule, see amendments): the manifest's `next_file_id` is
  the end of a lease of ids the process may use. The checkpointer allocates ids from
  `[allocated, next_file_id)`; when the lease is exhausted, it first writes a manifest equal to
  the current one with `next_file_id += FILE_ID_LEASE` (a "lease extension"), and only after
  that manifest is durable hands out the next id. Consequently **every id-named file that
  exists has an id below the `next_file_id` of a durable manifest**, and at recovery:
  - an id-named file with id `< next_file_id` that the chosen manifest does not reference is an
    **orphan** (an uninstalled checkpoint, flush or compaction output, a replaced file whose
    deletion did not finish, or a file of a torn newer manifest);
  - an id-named file with id `≥ next_file_id` cannot come from this protocol (a lease extension
    that was torn hands out no ids); it is reported in `RecoveryReport::newer_files` and left,
    which is ADR-0018's "belongs to a torn newer manifest, left and reported" made exact.
  - Recovery's own allocations start at `max(next_file_id_of_chosen, highest id on disk + 1)`
    and the first manifest it writes takes a lease above that, so nothing it writes can collide
    with a left file.
- **Common envelope.** Every id-named file starts with a 16-byte header: bytes 0..8 the kind's
  magic (`NXSYS\0\0\x01`, `NXTBL\0\0\x01`, `NXRUN\0\0\x01`; the last byte is the format
  version), bytes 8..16 the `FileId` (u64 LE), which must equal the name's id. System and table
  files end with the **small-file footer** (32 bytes, at `len − 32`):

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | `body_len: u64` — bytes between the header and the footer; `len = 16 + body_len + 32` |
| 8 | 8 | `count: u64` — system: catalog records; table: rows |
| 16 | 4 | `body_crc: u32` = crc32c(header ‖ body), computed incrementally while writing |
| 20 | 4 | reserved, 0 |
| 24 | 4 | magic `NXFT` |
| 28 | 4 | `footer_crc: u32` = crc32c(footer bytes 0..28) |

  The manifest's `FileRef::footer_crc` is this `footer_crc` (13b's run footer has its own
  layout and its own `footer_crc`, same role). Opening a referenced file checks, in order:
  present in the listing, `len` equal, footer magic and `footer_crc` valid and equal to the
  reference, header magic and id. Small files are then read in full and `body_crc` checked;
  any failure is `CheckpointCorrupted { file, reason }` naming the check. The same error is
  used for every component file (the name stays for compatibility; it means "a file a durable
  manifest references is not what it recorded").

### System component file (`<id>.sys`)

Body (little-endian, `rizzdb_log::codec` primitives):

```text
replay_from     u64      must equal the manifest's checkpoint_ts
next_txn_id     u64
count × {
  len           u32
  payload       encode_record(Record::Catalog(c))   // the WAL format 2 payload, unchanged
}
```

- The records are the **catalog history** (ADR-0018: "the catalog history and `next_txn_id`"):
  every DDL record ever committed with `commit_ts ≤ replay_from`, in commit order, with
  `catalog_version = 1, 2, …` (P0's rule: one version per DDL). The footer's `count` equals the
  number of records. Reusing the WAL record codec keeps one encoding for DDL; Phase 16's new
  catalog changes are new `CatalogChange` variants there and need no system format change.
- Decode checks: `count` records, ascending `commit_ts`, dense versions, each `commit_ts ≤
  replay_from`, each change valid against the history before it (the existing
  `validate_meta` catalog rules, applied record by record).

```rust
// rizzdb_log::history
/// Every catalog record with its commit timestamp; answers "the catalog at ts".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogHistory { records: Vec<CatalogRecord> }
impl CatalogHistory {
    pub fn from_meta(meta: &DurableMeta) -> Self;            // P0 DDL is creates only: sort by created_at
    pub fn push(&mut self, record: &CatalogRecord) -> Result<(), String>;   // validated, ascending
    pub fn version_at(&self, ts: Timestamp) -> CatalogVersion;               // records with commit_ts ≤ ts
    pub fn table_at(&self, id: TableId, ts: Timestamp) -> Option<(&TableDef, Timestamp)>;
    pub fn meta_at(&self, ts: Timestamp) -> DurableMeta;     // catalog part; counters filled by the caller
    pub fn records(&self) -> &[CatalogRecord];
}
```

The engine keeps the history **incrementally** (review 13a-10): `CommitSection` holds an
`Arc<CatalogHistory>` replaced (copy-on-write, O(DDL)) by every DDL commit after the WAL write, and
`DurableMeta`'s catalog part is a `CatalogView` over it; the checkpoint capture clones the `Arc`.
`from_meta` remains for the format 1 upgrade and for `MirroredDurable`.

### Full-state table file (`<id>.tbl`)

The durable form of the reference authority and the columnar test authority (ADR-0013: "a
full-state checkpoint wrapped as one component"). Body:

```text
table_id        u32
created_at      u64
written_at      u64      the checkpoint timestamp the file was written at; a carried-forward
                         entry keeps the file, so the rule is written_at ≤ entry.replay_from
next_sequence   u64      at written_at; rule: ≤ entry.next_sequence
count × {                // the footer's count
  row_id        u32 partition (0) | u64 sequence
  commit_ts     u64      created_at < commit_ts ≤ written_at
  row           put_row encoding
}                        // strictly ascending RowId; live rows only, latest version
```

- The per-row encoding is P0's checkpoint row encoding; only the envelope and the position of
  the count (footer, so the file streams) differ. Byte equality with `DurableState::encode`
  (Phase 10 exit criterion 6) is therefore replaced by **content equality**: decoding the
  component files of a manifest yields exactly the state the shadow validator held at the
  manifest's points (test plan).
- **Streaming writer** (`TableFileWriter`): `new(vfs, id, header) → push_chunk(&RowChunk) →
  finish() -> FileRef`. Encodes rows into a buffer and appends it when it exceeds 1 MiB;
  `body_crc` via `crc32c_append`; checks the Phase 10 chunk contract while writing (ascending
  rows, `commit_ts` within the lifetime, advancing resume points) and fails with
  `CheckpointCorrupted` naming the file **before the manifest is written** (the file is then an
  orphan; the previous component stays in force). `CheckpointStats::max_buffered` records the
  largest buffer (exit criterion 9).
- **Streaming reader** (`TableFileReader`): verifies the footer, then reads the body in
  `read_at` slices of 1 MiB, yielding rows; `body_crc` is checked at the end, before the
  authority is handed to the engine (a failure aborts the open). Memory: one slice plus the
  authority being filled.

### Manifest format 2

File `MANIFEST-<n:020>` (naming, numbering and fallback rules of ADR-0012 unchanged: `n` is
one more than the highest number of any `MANIFEST-*` name, valid or not; recovery uses the
highest valid one).

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | magic `NXMAN\0\0\x02` |
| 8 | 8 | `n: u64` (equals the name) |
| 16 | 8 | `checkpoint_ts: u64` — the system component's `replay_from` |
| 24 | 8 | `next_file_id: u64` — end of the id lease |
| 32 | 4 | `entry_count: u32` |
| 36 | … | entries |
| len − 4 | 4 | crc32c of every preceding byte |

Each entry is `kind: u8 | kind_version: u8 (= 1) | body_len: u32 | body`. `FileRef` encodes as
`id: u64 | len: u64 | footer_crc: u32` (20 bytes).

| Kind | Body |
| --- | --- |
| 1 system | `replay_from: u64` (= `checkpoint_ts`) \| `file: FileRef` |
| 2 table, full-state | `table: u32` \| `replay_from: u64` \| `next_sequence: u64` \| `file: FileRef` |
| 3 table, LSM (13b) | `table: u32` \| `replay_from: u64` \| `next_sequence: u64` \| `live_bytes: u64` \| `rows: Tree` \| `keys: Tree` |
| 4 derived | `rep: u8` (1 projection, 2 index) \| `id: u32` \| `state: u8` (1 = rebuild-required) |

`Tree` = `level_count: u8` (1..=7) then, per level, `run_count: u32` and that many `RunRef`;
`RunRef` = `file: FileRef | entries: u64 | data_bytes: u64 | min_ts: u64 | max_ts: u64 |
min_key: u32 len + bytes | max_key: u32 len + bytes`. Level 0 lists runs newest first; the
meaning of the fields is 13b's (its "Manifest entry" section), the codec and the structural
rules below are 13a's.

```rust
// rizzdb_log::manifest
pub struct ManifestV2 {
    pub n: u64, pub checkpoint_ts: Timestamp, pub next_file_id: FileId,
    pub system: SystemEntry,                                  // { replay_from, file }
    pub tables: BTreeMap<TableId, TableComponent>,
    pub derived: BTreeMap<RepKey, DerivedState>,              // RepKey: (rep kind, id)
}
pub enum TableComponent { FullState(FullStateEntry), Lsm(LsmEntry) }
/// `file` is `None` only in the manifest `plan` synthesizes for a format 1 database (in memory,
/// never encoded: `encode` returns an error for it, review 13a-2.1); a decoded entry always has one.
pub struct FullStateEntry { pub table: TableId, pub replay_from: Timestamp, pub next_sequence: u64, pub file: Option<FileRef> }
pub struct LsmEntry { pub table: TableId, pub replay_from: Timestamp, pub next_sequence: u64,
                      pub live_bytes: u64, pub rows: LsmTree, pub keys: LsmTree }
pub struct LsmTree { pub levels: Vec<Vec<RunRef>> }
pub struct RunRef { pub file: FileRef, pub entries: u64, pub data_bytes: u64,
                    pub min_ts: Timestamp, pub max_ts: Timestamp, pub min_key: Box<[u8]>, pub max_key: Box<[u8]> }
pub enum DerivedState { RebuildRequired }
pub enum AnyManifest { V1(Manifest), V2(ManifestV2) }       // `Manifest` is today's format 1
impl ManifestV2 {
    pub fn encode(&self) -> Vec<u8>;
    pub fn decode(name: &str, data: &[u8]) -> Option<Self>;   // None: torn, CRC, or a rule below
    pub fn decode_checked(name: &str, data: &[u8]) -> Result<Self, String>;  // the rule (tests, reports)
    pub fn min_replay_from(&self) -> Timestamp;               // over system and tables
    pub fn files(&self) -> impl Iterator<Item = FileRef> + '_;
}
pub fn newest_valid_manifest(vfs: &dyn Vfs, names: &[String]) -> Result<Option<AnyManifest>>;
```

**Manifest decode rules** (a violation makes the file invalid, like a CRC mismatch, so a
semantically broken newest manifest falls back to the previous one; `decode_checked` names the
rule): magic and CRC; `n` equals the name; every system and full-state entry carries a `FileRef`
with id ≥ 1 (id 0 is invalid; review 13a-2.1); entries consumed exactly (`body_len`); known kind and
`kind_version`; exactly one system entry, first, with `replay_from == checkpoint_ts`; table
entries in ascending table id, unique; derived entries in ascending `(rep, id)`, unique; every
`FileRef::id` below `next_file_id` and referenced once; LSM trees: `level_count` 1..=7, level 0
`max_ts` non-increasing, levels ≥ 1 sorted by `min_key` with `max_key[i] < min_key[i+1]`, every
run `min_key ≤ max_key`, `min_ts ≤ max_ts ≤ replay_from`; total length ≤ 64 MiB.

**Unsupported, not invalid** (code review of item 1): a manifest whose CRC is valid but whose
format byte (magic byte 7) is neither 1 nor 2, or which has an entry with an unknown kind or
`kind_version`, was written by a newer binary. It is **unsupported**: `newest_valid_manifest`
fails with `Error::Unsupported` naming it instead of falling back to an older manifest (whose
files the newer binary may already have deleted). Torn files, CRC mismatches and the rules above
stay **invalid** (fallback). `AnyManifest::decode_outcome` returns `Valid`, `Invalid(rule)` or
`Unsupported(reason)`.

Format 1 manifests stay decodable forever (P1 compatibility: "P1 binaries open P0 databases").

### Checkpointer v2 (`rizzdb_log::checkpoint`)

ADR-0012's single writer of manifests and the only component that deletes durable files. In the
engine it sits behind the **manifest mutex** (`EngineInner::manifest`, the former checkpoint
mutex, see "Engine checkpoint").

```rust
pub struct Checkpointer { vfs: Arc<dyn Vfs>, current: ManifestV2, allocated: u64,
                          retired: RetireQueue, probe: Option<PhaseProbe>, stats: CheckpointStats }
/// Files no longer used in memory; deleted by `cleanup` once the current manifest does not
/// reference them. Cloned into components that drop files later (13b runs).
#[derive(Clone, Default)]
pub struct RetireQueue(Arc<Mutex<Vec<FileId>>>);             // leaf lock, O(1) holds
impl Checkpointer {
    pub fn current(&self) -> &ManifestV2;
    /// The next id of the lease; extends the lease first (one manifest write) if it is used up.
    pub fn allocate(&mut self) -> Result<FileId>;
    /// Writes `next` as manifest `n + 1` (the checkpointer sets `n` and `next_file_id`), syncs it
    /// and the directory, and makes it current. Files the old manifest referenced and `next`
    /// does not are **not** deleted here: the caller retires them when memory no longer uses them.
    pub fn install(&mut self, next: ManifestV2) -> Result<()>;
    pub fn retire_queue(&self) -> RetireQueue;
    /// Deletes: retired files the current manifest does not reference; manifests numbered below
    /// the current one; P0 `checkpoint-*.ckpt` files once the current manifest is format 2;
    /// `.tmp` files; WAL segments whose successor starts at or below `min_replay_from + 1`.
    /// Errors are ignored (cleanup repeats later).
    pub fn cleanup(&mut self);
    pub fn stats(&self) -> &CheckpointStats;                  // bytes written per kind, max_buffered, installs
}
```

- **Install order** (ADR-0012, unchanged in substance): every new file referenced by `next` was
  synced and the directory synced by its writer → create `MANIFEST-<n+1>`, append, `sync`,
  `sync_dir` → `current = next`. On an error after the create, the file is removed and the
  directory synced (best effort, P0 rule: a restart must not choose a manifest whose bytes may
  not be durable), `current` is unchanged, the error is returned; nothing is poisoned. **If that
  removal or its `sync_dir` does not succeed** (review 13a-2.2), the failed manifest may still be
  chosen by a restart, so the files written for it are **not retired** (they stay on disk,
  unreferenced by `current` but possibly referenced by the failed manifest) and cleanup suspends
  every deletion until a later install succeeds; that install's manifest numbers above the failed
  one, after which the failed attempt's files are ordinary orphans for the next recovery.
- **Manifest numbers** come from the directory listing at each install (ADR-0012: one more than
  the highest `MANIFEST-*` name, valid or not), never from `current.n + 1` alone (review 13a-5).
- **A retired file leaves the retire queue only after its `remove` and the following `sync_dir`
  both succeeded** (a `remove` that fails with "not found" counts as removed and is followed by the
  `sync_dir` like any other; review 13a-2.6). On an error, the file stays queued and cleanup **suspends deletions** (of
  retired files, manifests and segments) until a later `install` succeeds, so a failing device
  never accumulates half-deleted state and no deletion is attempted before a manifest that no
  longer names the file is durable (review 13a-5).
- **Manifests numbered above the chosen one at recovery** (fixed in `RecoveryPlan` at plan time:
  `kept_manifests`) are never deleted by that recovery's cleanup nor by runtime cleanup of the same
  process; the next recovery treats them as older manifests (ADR-0012 unchanged: files newer than
  the chosen manifest stay for inspection until a restart; review 13a-7).
- **Cleanup never deletes a referenced file**: it re-checks against `current` immediately before
  each `remove`, under the manifest mutex, so a retired id that a later install references again
  (none does by protocol; checked) is kept.
- `write_from` and `write(&DurableState)` remain as test-facing wrappers that build a manifest of
  full-state components from a `DurableState` (`MirroredDurable`, bootstrap is separate).
- **Bootstrap:** writes `<1>.sys` (empty history, `replay_from = 0`, `next_txn_id = 0`) and
  `MANIFEST-1` with `next_file_id = 1 + FILE_ID_LEASE`. `holds_data` (a directory without a valid
  manifest) is true if a WAL segment holds data (Phase 9 rule), a P0 `checkpoint-*.ckpt` above
  timestamp 0 exists, or an id-named file with id > 1 exists (only a completed bootstrap followed
  by a checkpoint creates one); bootstrap leftovers (`<1>.sys`, a torn `MANIFEST-1`) are
  removed by `create` as today.

### Authority trait, Phase 13 shape (ADR-0013)

Durability moves into the trait (RFC 8.1's `durable_state`/`checkpoint`/`recover`/
`replay_from`); the transitional `restore` and `finish_recovery` go.

```rust
/// One mutation as applied, with what the engine knows about the version it supersedes.
pub struct Applied<'a> {
    pub mutation: &'a RowMutation,
    /// `None` for an insert; for an update or delete, the superseded version's encoded length
    /// (`row_len`) and its primary key. Exact: first-committer-wins guarantees the version the
    /// transaction read at `read_ts` is the one it supersedes; at replay, from the validation read.
    pub prev: Option<Prev<'a>>,
}
pub struct Prev<'a> { pub len: u32, pub key: &'a Value }

/// What a checkpoint captured for one table in the commit section (no I/O).
pub struct CheckpointTicket { pub ts: Timestamp, pub next_sequence: u64, pub dirty: bool, pub token: u64 }

pub trait Authority: Send + Sync {
    // unchanged from Phase 11 except `apply`'s argument (reads stay infallible in 13a;
    // 13b makes them return `Result`).
    fn apply(&self, commit_ts: Timestamp, mutations: &[Applied<'_>]);

    /// The manifest entry this authority is durable as (its last installed component); `None`
    /// for a table created after the current manifest (no entry yet).
    fn component(&self) -> Option<TableComponent>;
    /// Whether the next checkpoint must write files even if no mutation was applied: no entry,
    /// or an entry without a file (an upgraded P0 table's synthesized entry, review 13a-2).
    fn needs_write(&self) -> bool;
    /// Commit section, O(1), no I/O: a checkpoint at `ts` (= `visible_ts`). `dirty`: a mutation
    /// was applied after `component().replay_from`, or `needs_write()`.
    fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket;
    /// Outside every engine lock (may do I/O): writes the component's files for the ticket,
    /// reading rows at `pin_ts` (the checkpoint's maintenance pin, = `ticket.ts`) in chunks of
    /// `work_batch`; returns the edit the checkpoint's install applies to the **current**
    /// manifest entry of the table. Not called for a clean ticket (the engine uses
    /// `RaiseReplayFrom(ticket.ts)`: carried forward).
    fn write_checkpoint(&self, ticket: &CheckpointTicket, pin_ts: Timestamp,
                        files: &mut ComponentFiles<'_>) -> Result<ComponentEdit>;
    /// After the manifest naming `entry` is durable (manifest mutex held): adopt it; this is the
    /// only place an installed edit becomes visible in memory. Full-state: O(1). LSM (13b): builds
    /// the new `Version` (O(runs) under the manifest mutex) and swaps the root in O(1).
    fn installed(&self, entry: &TableComponent);
    /// Recovery: the replay of records above `component().replay_from` ended at `visible_ts`;
    /// coverage becomes `[visible_ts, visible_ts]` (ADR-0006: only latest versions are needed).
    fn end_replay(&self, visible_ts: Timestamp);
}
/// How a checkpoint changes a table's entry. Edits, not whole entries, because 13b's flushes and
/// compactions install the same table's entry while a checkpoint writes files: applying an edit
/// to the entry current at install time never undoes their installs.
pub enum ComponentEdit {
    /// Full-state: the new file (the entry is replaced; only checkpoints write full-state files).
    Replace(TableComponent),
    /// `replay_from = max(replay_from, ts)` and `next_sequence = max(next_sequence, n)`; files kept.
    /// Clean tables, and 13b's LSM tables after their memtables up to `ts` were flushed.
    RaiseReplayFrom { ts: Timestamp, next_sequence: u64 },
    /// 13b (LSM entries only; review 13a-2.5): `rows` and `keys` runs are put at the **front** of
    /// their trees' level 0 (newest), `replay_from = max(replay_from, ts)`, `next_sequence =
    /// max(.., next_sequence)`, `live_bytes` = the given value. Edits of one table are applied in
    /// the order their runs were frozen (oldest first), so added runs are newer than every L0 run
    /// already listed and older than any added later. Applied to a missing entry (a table created
    /// after the current manifest) it creates the LSM entry with empty levels first.
    AddL0Runs { rows: Vec<RunRef>, keys: Vec<RunRef>, ts: Timestamp, next_sequence: u64, live_bytes: u64 },
}
/// Id allocation through the manifest mutex and the record of files created (retired on error).
pub struct ComponentFiles<'a> { /* &Mutex<Checkpointer>, vfs, created: Vec<FileId> */ }
impl ComponentFiles<'_> { pub fn allocate(&mut self) -> Result<FileId>; pub fn vfs(&self) -> &dyn Vfs; }
```

- **Construction** stays engine-private (`EngineInner::new_authority`, the only place naming
  authority types): `create(def, created_at, next_sequence)` for a new table, and
  `open(def, created_at, &TableComponent, vfs) -> Result<Arc<dyn Authority>>` at recovery. For a
  full-state entry, `open` streams the `.tbl` file into the authority (`RefAuthority::load_row`,
  `AppendOnlyColumnar::load_row`, crate-private) with coverage `[replay_from, replay_from]` and
  `applied_through = replay_from`.
- **Dirty tracking:** each authority keeps `last_mutation_ts` (set in `apply` when its slice is
  non-empty); `dirty = needs_write() || last_mutation_ts > component().replay_from`. Read in the
  commit section, so it is exact for the captured `ts`. A new empty table and an idle upgraded P0
  table are therefore written at the next checkpoint; the install checks that every full-state
  entry of `next` names a file that exists in the current manifest or was written by this
  checkpoint (review 13a-2), **in release builds too**: a violation fails the checkpoint with
  `CheckpointCorrupted` naming the table before the manifest is written (review 13a-2.6).
- **`Applied::prev`** is computed in `Txn::prepare` (outside the section) from the row the
  transaction read (`WriteOp::Update` and `WriteOp::Delete` gain `prev_len`; `Delete` already has
  the key). The reference authority debug-asserts it against its chain (a cross-check of the
  engine's bookkeeping); 13b's LSM authority needs it (retained bytes, live bytes, key
  tombstones). `next_sequence` in the ticket is `durable.meta().tables[t].next_sequence`.
- `changed_after`/`key_changed_after` stay (debug cross-check of the recent-change table) for as
  long as the reference authority exists as an oracle (Phase 8 retro).

### Engine checkpoint (amends Phase 10's protocol)

The Phase 10 checkpoint mutex held the checkpointer for the whole checkpoint. 13b's flushes and
compactions install manifests while a checkpoint writes files, so the mutex is split:

- **checkpoint-run mutex** (`EngineInner::checkpoint_run: Mutex<()>`): serializes
  `Engine::checkpoint()` calls; held for the whole checkpoint; never taken by anything else.
- **manifest mutex** (`EngineInner::manifest: Mutex<Checkpointer>`): held for id allocation, an
  install (manifest I/O: create, append, two syncs) and cleanup. Never held while waiting for the
  commit mutex, the store lock or an authority lock; the commit section never takes it.

`EngineInner::checkpoint()`:

1. Lock checkpoint-run.
2. **Capture** (commit section, O(tables + catalog), no I/O): poisoned → `Poisoned`; `header =
   durable.meta().clone()`; a maintenance pin (`Checkpoint`) at `C = header.visible_ts`; per
   table, `ticket = authority.begin_checkpoint(C, header.tables[t].next_sequence)`; the catalog
   history (an `Arc` clone). Release.
3. If the current manifest's `checkpoint_ts == C` and no ticket is dirty → done (no-op, as P0).
4. **Write** (no engine lock but the manifest mutex in short holds for `allocate`): the system
   file at `C` from the engine's catalog history (captured in step 2 with the header) and
   `header.next_txn_id`; for every
   dirty ticket, `write_checkpoint(ticket, C, files)`. Each writer syncs its file; then one
   `sync_dir`.
5. **Install** (manifest mutex): `next = current` with the new system entry (`replay_from = C`),
   each dirty table's edit applied to its current entry, each clean table's entry raised with
   `RaiseReplayFrom { ts: C, next_sequence }` from the ticket (carried forward), a
   `RebuildRequired` derived entry for every projection and index in `header`; `install(next)`;
   then, still under the manifest mutex,
   `installed(entry)` for every table, retire the replaced system and full-state files, and
   `cleanup()`.
6. Drop the pin. On an error in 4 or 5: retire the files this attempt created, return the error;
   the engine stays usable and the previous manifest stays in force.

Carrying forward is sound: a clean ticket means no mutation of the table committed in
`(replay_from, C]`, and `next_sequence` changes only with committed mutations (meta apply), so
the old file is the table's state at `C`. A table created after its predecessor manifest is
dirty by construction (its component is "none": `write_checkpoint` writes an empty file).

**Lock order (complete, 13a):** checkpoint-run mutex → commit mutex (capture only) → store lock
→ authority lock; checkpoint-run mutex → manifest mutex; manifest mutex → authority (only
`installed`, O(1)) → retire queue (leaf). **`allocate` (and therefore every lease extension) is
never called while a store or authority lock is held**: writers allocate before taking any engine
lock and between chunk reads (review 13a-8). Debug builds check the order with lock ranks: a
thread-local stack of held ranks in the timed lock helpers, asserting each acquisition ranks at or
above the top. **Total rank order** (review 13a-2.7; lower is taken first): checkpoint-run (1) <
GC mutex (2) < representation maintenance mutex, per-tree compaction mutex and table `flush`
mutex (3; 13b) < commit mutex (4) < store lock (5) < manifest mutex (6) < authority lock, LSM
writer and retained-log mutex (7) < LSM `install` (8) < root cells (9) < leaves: registry,
subscription queues, retire queue, cache shards, representation map locks (10). Equal ranks are
allowed only at rank 7 (the commit section applies authorities one at a time, but a debug
cross-check may read one authority while another's guard is alive) and rank 10 (leaves are never
nested by protocol, asserted separately). Every one of these mutexes goes through the timed
helpers (untimed ones record rank only). Two edges need care: the manifest mutex (6) is taken
after the store lock's rank, so nothing may hold a store or authority lock when it allocates or
installs; and a rank-3 mutex is never held when the commit mutex is taken except by the
representation handover and installs (Phase 11), which hold no `flush` or compaction mutex. The commit section never waits for the checkpoint-run
or manifest mutex. GC, representation and registry edges unchanged (Phase 11).

**Crash points of a checkpoint** (each tested at every `SimVfs` operation index, test plan):

| Point | Durable state | Recovery |
| --- | --- | --- |
| before or during file writes; after writes, before `sync_dir` | old manifest; new files partial, complete or (unsynced dir) absent | old components + WAL replay; new files are orphans (id < `next_file_id`), deleted by recovery's cleanup |
| lease extension torn or unsynced | old manifest | as above; no file with an id of the lost lease exists |
| `MANIFEST-<n+1>` torn | old manifest chosen; a higher-numbered invalid manifest exists | as above, but **no orphan is deleted in this recovery** (reported); recovery's own install numbers above the torn one, and the next recovery or runtime cleanup removes it and the orphans |
| manifest synced, directory not | either manifest | either is consistent: every file the new one names was synced and its directory entry synced before the manifest was created |
| after install, before or during cleanup | new manifest | obsolete files and covered segments are orphans or covered, deleted by recovery's cleanup or the next runtime cleanup |

### Recovery v2

`rizzdb-log` plans and replays; the engine opens authorities and re-persists. No full
`DurableState` is built (ADR-0013: the engine holds no second copy of the rows; 13b's tables do
not fit in memory).

```rust
// rizzdb_log::recovery
pub struct RecoveryPlan {
    pub manifest: ManifestV2,              // a format 1 database: synthesized, see "Upgrade"
    pub history: CatalogHistory,           // from the system file
    pub next_txn_id: TxnId,                // from the system file
    pub legacy: Option<DurableState>,      // format 1: the P0 checkpoint's state (rows included)
    pub newer_manifest_exists: bool,       // a MANIFEST-* numbered above the chosen one
    pub kept_manifests: Vec<String>,       // those names; this process never deletes them
    pub report: RecoveryReport,            // filled as recovery proceeds
}
/// Steps 1–2 of ADR-0018's recovery: choose the manifest, load and verify the system file.
pub fn plan(vfs: &Arc<dyn Vfs>) -> Result<RecoveryPlan>;

pub trait ReplayTarget {
    /// The `replay_from` of `table`'s component, or `None` if it has none yet.
    fn replay_from(&self, table: TableId) -> Option<Timestamp>;
    /// A replayed `CreateTable` at `ts` for a table the manifest does not name: create an empty
    /// component with `replay_from = ts` (ADR-0018).
    fn create_table(&mut self, def: &TableDef, ts: Timestamp) -> Result<()>;
    /// Row-level rules of the mutations of `record` whose table has `replay_from < ts`, against
    /// the table state at `ts − 1` **with the record's own context** (review 13a-3): the same
    /// `removed`/`seen` bookkeeping as `DurableState::validate` — a key freed by a delete in this
    /// record may be inserted by another mutation of it; two puts of one new key in one record are a
    /// duplicate even though neither is visible at `ts − 1`. Outer error: a read failed (I/O,
    /// corruption; recovery fails with it, whatever the policy). Inner: `Ok(prevs)` (one per
    /// mutation, `None` for skipped tables and inserts), or `Err(rule)` naming the mutation.
    fn validate(&mut self, ts: Timestamp, record: &CommitRecord)
        -> Result<std::result::Result<Vec<Option<OwnedPrev>>, String>>;
    /// Applies the mutations of `record` that belong to tables whose `replay_from < ts`
    /// (13b's LSM target may flush inline here, hence `Result`).
    fn apply(&mut self, record: &CommitRecord, prevs: &[Option<OwnedPrev>]) -> Result<()>;
}
pub struct OwnedPrev { pub len: u32, pub key: Value }
pub enum InvalidRecordPolicy { Fail, StopBefore }            // DurableConfig::invalid_record, default Fail
pub struct Replayed { pub visible_ts: Timestamp, pub meta: DurableMeta, pub replayed: usize,
                      pub torn_tail: bool, pub truncated: Option<Truncation> }
pub struct Truncation { pub first_lost: Timestamp, pub last_lost: Timestamp, pub records_lost: u64,
                        pub record: String, pub rule: String }
/// Step 2: streams the WAL from `min_replay_from + 1` into `target`.
pub fn replay(vfs: &dyn Vfs, plan: &mut RecoveryPlan, target: &mut dyn ReplayTarget,
              policy: InvalidRecordPolicy) -> Result<Replayed>;
/// Step 4 after the engine re-persisted: quarantine a truncated suffix, the fresh WAL segment,
/// orphan cleanup.
pub fn finish(vfs: &Arc<dyn Vfs>, plan: RecoveryPlan, replayed: &Replayed,
              checkpointer: &mut Checkpointer, segment_size: u64, wrote_manifest: bool)
              -> Result<(WalWriter, RecoveryReport)>;
```

**Algorithm.**

1. **Plan.** List the directory. `newest_valid_manifest`: none → `ManifestMissing` /
   `NotADatabase` (ADR-0012 rule, with the extended `holds_data`). Record
   `newer_manifest_exists` (any `MANIFEST-*` numbered above the chosen one) and
   `newer_files` (id-named files with id `≥ next_file_id`; format 1: P0's checkpoint-name rule).
   Format 2: open and verify the system file (`FileRef` checks, `body_crc`, decode rules,
   `replay_from == checkpoint_ts`); `history` and `next_txn_id` from it. Format 1: see "Upgrade".
2. **Open components** (engine): build the catalog from `history.meta_at(checkpoint_ts)`. Every
   table the history created at or before `checkpoint_ts` must have a table entry, and every
   table entry must be a table of the history (else `CheckpointCorrupted` naming the manifest
   and table). Every projection and index of the history must have a derived entry (else the
   same). `open` each table component (file checks, streamed load).
   **Lease extension** (review 13a-6, 13a-2.4; format 2 databases only, **never on the upgrade
   path**): before replay, install a manifest equal to the chosen one but with `next_file_id =
   max(next_file_id, highest id on disk + 1) + lease`, where `lease = FILE_ID_LEASE + 4 × ⌈(bytes
   of the segments to replay) / spill_unit⌉` and `spill_unit` is the engine's smallest memtable
   size (13b; `FILE_ID_LEASE` alone without LSM tables). Every id recovery allocates (spills,
   re-persist files) comes from this lease; no other manifest is written until the re-persist. If
   the lease runs out during replay anyway, spilling stops (the memtable grows past its bound),
   counted in `RecoveryReport::spill_lease_exhausted`, and replay continues correctly. On the
   upgrade path ids are allocated **in memory without a limit**, starting above every id on disk:
   `allocate` performs no lease extension before the re-persist, whose manifest sets
   `next_file_id` above the highest id used (review 13a-3.3); the synthesized `next_file_id` is
   already above every id on disk and the first
   manifest written is the re-persist's, which names files for every entry (an extension there
   would durably write a format 2 manifest whose synthesized entries have no files, losing the P0
   data: review 13a-2.1).
3. **Replay** (`replay`): `from = manifest.min_replay_from()`. Segments are read one at a time
   (`read_all` of one segment; replay memory is therefore one segment plus the targets. 13b's
   segment-size cap bounds only segments created after it applies (records are at most 16 MiB);
   older, larger segments are still read whole, which 13b's 4× reopen run checks and reports; the Phase 1/9 header, frame, density, torn-tail and format rules
   unchanged; `read_wal` becomes a segment iterator over the same code). The first replayed
   record must be `from + 1`, each next one `prev + 1`, across segments (`WalCorrupted`
   otherwise). Per record at `ts`:
   - **meta rules** (`DurableMeta::validate` against a meta whose catalog part is
     `history.meta_at(ts − 1)` and whose `visible_ts = ts − 1`): dense, `catalog_version ==
     history.version_at(ts − 1)` for a commit (`+ 1` for a catalog record), known tables (in the
     history at `ts − 1`), partition 0, sorted mutations, `check_row`;
   - a **catalog record** with `ts ≤ checkpoint_ts` must equal the history's record at `ts`
     (else `WalCorrupted`, "catalog record differs from the system component"); with `ts >
     checkpoint_ts` it is pushed to the history and, for `CreateTable`, `create_table` is called;
   - a **commit record**: for each mutation whose table has `replay_from < ts` (a table created
     after the manifest has `replay_from = created_at < ts`), `validate(ts, record)` once for the
     record; then `apply` with the returned `prev`s. Mutations of tables with `replay_from ≥ ts` are skipped (their
     component already holds them).
   - `next_txn_id = max(next_txn_id, txn_id + 1)` for **every** replayed commit, and each
     table's `next_sequence = max(component's, row_id.sequence + 1)` for every applied mutation
     (ADR-0018: replay raises `next_sequence` above every replayed `RowId`).
   - A meta-rule, history or row-level failure: policy `Fail` → `WalCorrupted { file, offset,
     reason: "<record.describe()>: <rule>" }`; policy `StopBefore` → stop (below). Frame,
     header, density and segment-order failures are always `WalCorrupted` (storage faults, not
     records the engine wrote).
   - After the last record: every component's `replay_from` must be `≤` the last replayed
     timestamp, or equal to `from` if nothing was replayed (`WalCorrupted`: "the WAL ends at
     `x` before component `<c>`'s replay point `y`"; a manifest at `y` is written only after
     every record `≤ y` was durable). `visible_ts = max(last replayed, max replay_from)`;
     `meta` = history at `visible_ts` with `next_txn_id` and every table's `next_sequence`.
4. **End replay** (engine): `end_replay(visible_ts)` on every authority.
5. **Re-persist** (engine): if anything was replayed, the tail was torn, the database was
   upgraded or truncated, run the engine checkpoint (above) at `visible_ts` with ids from the
   lease installed before replay (on the upgrade path: the synthesized lease, written by this
   checkpoint's own manifest) (every component is
   then at `visible_ts`, so every older segment is covered). Else no manifest is written (P0
   rule: a checkpoint at an unchanged state is a no-op).
6. **Finish** (`finish`):
   1. truncated (review 13a-4, 13a-2.3): first the `Truncation` is written to a side file
      `lost-<first_lost:020>-<k>.report` (smallest unused `k`; create, append, `sync`,
      `sync_dir`) — unless a **pending** report for this `first_lost` already exists (an earlier
      recovery crashed during the quarantine), which is kept and completed instead; then every segment
      holding a record `≥ first_lost` (the segment containing it and all later ones) is renamed,
      **newest segment first**, each rename followed by its own `sync_dir`, to
      `lost-<first_lost:020>-<segment_ts:020>-<k>.wal` with the smallest `k ≥ 0` not in use (a
      name `list_segments` never matches; unique across repeated truncations). Renaming newest
      first keeps the remaining `wal-*` segments a contiguous prefix after a crash at any point;
   2. truncated: rename the pending report to `lost-<first_lost:020>-<k>.done`, `sync_dir` (the
      loss is acknowledged: later recoveries list `.done` files in `RecoveryReport::lost_files`
      but do not report them as a new `truncated`);
   3. remove `wal-<visible_ts + 1>.log` if it exists, create the fresh segment (P0 step 4, Phase 9
      salt rule);
   4. **orphan cleanup**, only if this recovery wrote a manifest (P0 rule) **and**
      `!newer_manifest_exists` (the `kept_manifests` fixed at plan time are never deleted by this
      process, see the checkpointer): delete id-named files with id `< next_file_id` that the current
      manifest does not reference, `.tmp` files, the P0 checkpoint (format 2 current), older
      manifests, covered segments (`Checkpointer::cleanup` plus the orphan scan). Deleted names go
      to `RecoveryReport::orphans_deleted`; with a newer manifest, to `orphans_kept`.
7. **Representations:** every projection and index starts `Registered` and is rebuilt through
   the Phase 11 handover (their entries are `rebuild-required`), as today.

**The operator option** (`StopBefore`). At the first failing record `ts`: stop replay;
`visible_ts = ts − 1`; scan the rest of the WAL **frames only** (CRC-valid frames, no decode
beyond the timestamp) for `last_lost` and `records_lost`; fill `Truncation`. If `ts − 1` is below
some component's `replay_from` (the bad record is older than a durable component), recovery
fails with `WalCorrupted` as under `Fail`: stopping there cannot produce a consistent state. Then
steps 4–6 as above (re-persist is mandatory). After a crash during the quarantine, the remaining
`wal-*` segments are a contiguous prefix: if the segment holding the bad record is still among
them, the next recovery meets it again and the policy decides again (`StopBefore`: the same
truncated state; `Fail`: the same `WalCorrupted`); if it was already renamed, recovery finds no
record `≥ first_lost` and opens the truncated state under either policy. In both cases `plan`
reads any **pending** `lost-*.report` side file, reports it in `RecoveryReport::truncated` (the
loss is never silent) and `finish` acknowledges it (`.done`); acknowledged reports are only
listed. Lost commits were acknowledged: the option exists for
an operator who accepts that loss to get a database that opens; it is documented as such on
`InvalidRecordPolicy`, and the report is the only record of it besides the `lost-*.wal` files.

**Upgrade (format 1 → 2).** A format 1 manifest names one P0 checkpoint. `plan` loads it with the
existing `load_checkpoint` into `legacy` (P0 databases fit in memory by construction), and
synthesizes a `ManifestV2` in memory: `checkpoint_ts`, system entry at `checkpoint_ts` (no file),
`history = CatalogHistory::from_meta(&legacy.meta())`, `next_txn_id` from the state, one
full-state table entry per table with `replay_from = checkpoint_ts` and the state's
`next_sequence` (no file; `open` takes the rows from `legacy`), `next_file_id = 1 +
FILE_ID_LEASE` raised above any id-named file on disk. Replay and the forced re-persist follow;
the re-persist writes `MANIFEST-<n+1>` in format 2; `finish`'s cleanup then deletes the format 1
manifest and the P0 checkpoint (both older than the current manifest). WAL format 1 segments are
read by the Phase 9 rules. A crash before the format 2 manifest is durable leaves the format 1
database intact (the new files are orphans by id, deleted at the next successful recovery).

**`RecoveryReport`** (extended): `replayed`, `torn_tail`, `checkpointed`, `newer_files` (as
today); `upgraded: bool`, `min_replay_from`, `components: usize`, `orphans_deleted`,
`orphans_kept`, `truncated: Option<Truncation>`.

### `Durable` and `MirroredDurable`

- `Durable::create` bootstraps (format 2) as today. `Durable::open` is replaced by the engine
  driving the steps (`Engine::open`):

  ```rust
  let mut plan = recovery::plan(&vfs)?;
  let mut checkpointer = plan.checkpointer(vfs.clone());       // current = plan.manifest, lease above the disk
  let mut target = EngineReplay::open(&plan, &config, &vfs)?;  // authorities from components (step 2)
  let replayed = recovery::replay(vfs.as_ref(), &mut plan, &mut target, config.durable.invalid_record)?;
  target.end_replay(replayed.visible_ts);
  let inner = EngineInner::from_recovered(target, &replayed, checkpointer, config); // no WAL writer yet
  let wrote = inner.repersist_if_needed(&plan, &replayed)?;    // the engine checkpoint path (step 5)
  let (wal, report) = recovery::finish(&vfs, plan, &replayed, &mut inner.manifest_lock(), segment, wrote)?;
  inner.attach_durable(Durable::from_recovered(replayed.meta, wal, report));
  ```

  No commit is accepted before `attach_durable` (the fresh segment exists); the re-persist
  checkpoint's capture reads the meta from `replayed` instead of `Durable`. Names other than
  `plan`, `replay`, `finish` and the trait methods are the implementer's.
- `MirroredDurable` (the P0 facade for `rizzdb-log`'s own tests) keeps its API; its `DurableState`
  implements `ReplayTarget` (validation = today's `DurableState::validate`), and its checkpoint
  writes full-state components for every table (no carry-forward: it has no dirty tracking).
  The `rizzdb-log` recovery and crash tests keep asserting what they assert through it.
- `Opened::state` disappears; the shadow validator already seeds itself from the engine (Phase
  10 item 6b).

### Concurrency

- The checkpoint's commit-section hold grows by one `begin_checkpoint` per table (O(1) each: an
  atomic load and a struct); `tests/work_bound.rs` asserts that the capture hold reports no row
  work (as Phase 10).
- File writes, syncs and manifest installs run with no lock the commit section waits for. The
  manifest mutex is held across manifest I/O, which only checkpoints, (13b) flushes and
  compaction installs wait for.
- Chunked full-state writes read through the checkpoint's maintenance pin (Phase 10: the pin
  keeps every version the chunks read; the interleaving tests run GC after each hook commit).
- No new publication protocol: a checkpoint publishes nothing in memory except `installed()`,
  which only replaces the authority's `component()` value (a mutex-protected field read by the
  next capture). No loom model is added in 13a; the existing models pass.

### ADR amendments on acceptance

ADR-0018's manifest part is accepted with these clarifications (recorded in its `Amendments`
section in the approval commit):

1. **Id lease:** `next_file_id` is the end of a lease of `FILE_ID_LEASE` ids, extended by a
   manifest write before any id beyond it is used; hence every id-named file has an id below
   some durable manifest's `next_file_id`, unreferenced ids below it are orphans, and ids at or
   above it are reported and left. Recovery's allocations start above the highest id on disk.
2. **Orphan deletion runs at recovery only**, after a manifest that recovery wrote, and not
   while a manifest numbered above the chosen one exists (then the orphans are reported and kept
   until the next recovery). At runtime, cleanup deletes only files retired by their owners.
3. **Full-snapshot manifests** (one new `MANIFEST-n` per install; no edit log), as ADR-0012.
4. **Id-named files are written in place**, synced, and made reachable only by a manifest.
5. **Catalog history** = the catalog records with `commit_ts ≤` the system component's
   `replay_from`, encoded with the WAL record codec; replayed catalog records at or below it are
   checked against it.
6. **Carry-forward:** a table component unchanged since its `replay_from` keeps its files and its
   entry's `replay_from` is raised by the checkpoint.
7. In Phase 13 every derived representation is listed as `rebuild-required` (persisted
   representations arrive in Phase 14).
8. **Row-level validation at recovery** reads the recovering authority at `commit_ts − 1`; no
   full state is built.
9. **Operator option** `InvalidRecordPolicy::StopBefore` (ADR-0017 amendment 8's follow-up),
   with the WAL suffix moved to `lost-*.wal` after the re-persist; default `Fail`.
10. **Replay streams** one segment at a time.
11. A format 1 database always gets a format 2 manifest at its first recovery (forced
    re-persist), after which its P0 files are deleted.
12. (ADR-0018 amendment 13) A CRC-valid manifest with an unknown format byte, entry kind or `kind_version` is
    **unsupported** (recovery fails with `Unsupported`), not invalid: recovery never falls back
    past a manifest a newer binary wrote (code review of item 1).

## Test plan

| Test | Kind | Proves |
| --- | --- | --- |
| Manifest v2 codec: random manifests (every kind, LSM trees with 1–7 levels, empty and large keys, derived entries) round-trip; every truncation and every single-bit flip → `None`; each decode rule violated once by a crafted manifest with a valid CRC → `decode_checked` names it | proptest + unit | 1 |
| File envelope: system and table files round-trip; every truncation, bit flip, wrong id in the header, wrong name, `len`/`footer_crc` mismatch with the `FileRef` → `CheckpointCorrupted` naming the check | proptest + unit | 1, 3 |
| `CatalogHistory`: `version_at`, `table_at`, `meta_at` against a model on random DDL sequences; `from_meta` equals the history of the records that built the meta | proptest | 3 |
| Streaming table writer: 100 000 rows in chunks of 1–1 024; `max_buffered ≤` one chunk + 1 MiB; reader yields the rows; contract violations fail before any manifest is written | unit | 9 |
| Lease: 3 × `FILE_ID_LEASE` allocations write exactly 3 extension manifests; a crash at every operation of an extension: no file with an unleased id; recovery's first id is above every id on disk | unit + crash | 7 |
| Carry-forward: two tables, one idle across 10 checkpoints (file id unchanged, `replay_from` = each checkpoint, bytes written = changed table + system file); a table created after the last checkpoint is written at the next one | integration | 2 |
| Retention: components at different `replay_from` → only fully covered segments deleted; `rebuild-required` entries ignored | unit | 8 |
| Commit-context validation: a record deleting a row and inserting another row with the same key replays (positive); a record inserting two rows with one new key fails naming the second (negative); both against `DurableState::validate`'s verdicts | integration | 4 |
| New empty table and idle upgraded P0 table: the next checkpoint writes their `.tbl` files; the install assertion fires for a crafted entry without a file | integration | 2, 6 |
| Carried-forward table: its file's `written_at` stays below the raised `replay_from`, the decode checks accept it, a reopen loads it | integration | 2, 3 |
| Upgrade crash safety: no manifest is written before the re-persist on the upgrade path (operation log); a crafted format 2 manifest with a full-state entry without a file, or with file id 0, is invalid | unit + crash | 6 |
| Pre-replay lease extension: written once, before replay; replay writes no manifest; the lease covers the spills of a long tail; exhausting it (tiny lease) stops spilling and recovery still succeeds | integration | 7 |
| Failed install whose removal fails (`SimVfs` faults on `remove` and `sync_dir`): the attempt's files are not retired, deletions stay suspended until the next successful install, a restart choosing the failed manifest opens consistently | unit + crash | 7 |
| Reports: two truncations give distinct `lost-*-<k>.report` names; a crash during the quarantine keeps the pending report and the next recovery completes it; `.done` reports are listed, not reported as new | integration + crash | 5 |
| Retire semantics: a `remove` or `sync_dir` failure (`SimVfs` faults) keeps the file queued and suspends deletions until the next successful install; manifests above the chosen one survive the recovery and the process | unit | 7 |
| Recovery matrix (engine, `SimVfs`; fixtures from the test-only `FixtureBuilder` in `rizzdb-log::testing`, which writes a `ManifestV2` with chosen components at chosen `replay_from`s, their files and WAL segments from a record list, review 13a-9): for each of {system ahead of every table, two tables at different points, table created after the manifest, idle carried table, torn tail, empty tail}, crash and recover; state equals the model at the recovered `visible_ts`; `RecoveryReport` fields as expected | integration | 3 |
| Replay contiguity: a gap after `min_replay_from`, a WAL ending before a component's `replay_from`, a catalog record differing from the history, a commit with a wrong `catalog_version` → `WalCorrupted` with the reason | unit | 3, 4 |
| Row-level validation: WALs with a delete of a missing row, a changed key, a duplicate key (written with `break_uniqueness` or crafted) → `WalCorrupted` naming ts, kind, table, `RowId`, key, rule; the same records replayed into a table whose `replay_from` is above them are skipped and recovery succeeds | integration | 4 |
| Operator option: the bad-record WAL with `StopBefore` → state at `ts − 1`, `Truncation` exact (first, last, count, rule), `lost-*.wal` present, reopen with `Fail` succeeds; a bad record older than a component's `replay_from` → `WalCorrupted` even with `StopBefore`; crash at every operation of the stop-before recovery (including each rename and the side file) → reopen with `StopBefore` yields the same truncated state; with `Fail` either the same `WalCorrupted` (bad segment not yet renamed) or the truncated state (renamed), always with `truncated` reported from the side file once it is durable; two successive truncations produce distinct `lost-*` names | integration + crash | 5 |
| Upgrade: fixtures written by test-only format 1 writers (`write_manifest_v1` + the P0 checkpoint encoder kept in tests, format 1 and format 2 WAL segments, tables, projections, indexes): open → state equal to the model; manifest format 2; P0 files gone after cleanup; representations rebuilt; crash at every operation of the upgrading recovery → reopen gives the same state | integration + crash | 6 |
| Checkpoint crash at every operation (`SimVfs`, 3 tables of which 1 idle, a projection, an index, `work_batch = 2`, 256-byte segments, a commit and a GC before every chunk read and file operation, Phase 10's interleaving harness): recovery equals the model at the recovered `visible_ts`, every acknowledged commit present; a **second** recovery leaves exactly the referenced files, the current manifest and the needed segments; with a torn newer manifest the first recovery deletes nothing (`orphans_kept`) and the second does | crash | 3, 7 |
| Content equality replaces byte equality: after every checkpoint of the crash loop and of the interleaving tests, decoding the manifest's system and table files gives exactly the shadow validator's state at `checkpoint_ts` (for carried tables: their file equals the state at the new `replay_from`). Must fail with the checkpoint pin dropped before the chunk reads (checked once by hand, Phase 10 retro) | differential | 2, 10 |
| Crash loop (`rizzdb-experiment crash --iterations 20`, reference authority) and process-kill test (20 iterations), both with the shadow validator | crash | 10 |
| `MirroredDurable`: the existing `rizzdb-log` recovery and crash tests pass unchanged in what they assert | existing | 10 |
| Work bound: the checkpoint capture reports no row work; `max_work ≤ 1 024` for every class but `Commit` (unchanged test, now with carried and dirty tables) | CI | 10 |

## Open questions

None. Decided by agent judgment (P1 delegated by the user, 2026-11-02):

1. **Split into 13a and 13b**, two spec files, with the LSM manifest entry defined in 13a (reasons
   in "Split of Phase 13").
2. **Id lease of 1 024 ids** recorded in the manifest, instead of LevelDB's in-memory
   `pending_outputs_`: recovery classifies files by id alone, and ADR-0018's "higher ids are a
   torn newer manifest's" becomes exact.
3. **Orphans deleted only at recovery**, and not while a higher-numbered manifest exists (one
   restart of inspection window for a torn manifest's files, which ADR-0012 wanted kept).
4. **Full-snapshot manifests** (tens of KB at most in Phase 13; an edit log is a later
   optimization if install cost is measured).
5. **Id-named files written in place** (no `.tmp` + rename): one rename and one directory sync
   fewer per file, and unreferenced files are orphans anyway.
6. **One envelope for every data file**, with the manifest recording `len` and the footer CRC;
   small files carry a whole-body CRC, runs (13b) per-block CRCs, so opening a large run never
   reads it whole.
7. **Catalog history as WAL catalog records** in the system file: one DDL encoding, Phase 16-ready.
8. **Carry-forward of unchanged table components**, so idle tables neither cost checkpoint I/O
   nor hold back WAL retention (groundwork for P1 exit criterion 5).
9. **Derived entries always `rebuild-required`** in Phase 13: the flag gets its real meaning
   (rebuild through the handover) without persisted representations.
10. **Recovery validates row-level rules through the authority at `ts − 1`** rather than a full
    in-memory state: needed for 13b, identical verdicts for the reference authority (tested with
    the Phase 10 bad-record cases).
11. **The operator option lands here** (not in a later phase): recovery v2 rewrites the replay
    loop anyway, the option is component-agnostic, and Phase 10 promised it to Phase 13. Scope is
    limited to records with valid frames that violate record rules; storage corruption stays a
    hard failure. Default `Fail`.
12. **Streaming replay**, one segment in memory, so recovery memory does not grow with the WAL
    tail (13b's 4× memory run).
13. **Forced re-persist on upgrade**: a format 1 database is format 2 after its first open.
14. **Checkpoint mutex split** into checkpoint-run and manifest mutexes (13b's installs must not
    wait for a checkpoint's file writes).
15. **Streaming full-state files** with the row count in the footer; byte equality with the P0
    encoding is replaced by content equality of decoded component files.
16. **`Applied::prev`** (superseded length and key) passed to `apply`, computed outside the
    commit section; the reference cross-checks it, 13b needs it.
17. **No `storage` table option in 13a**; 13b adds the storage kind to `CreateTable`
    (`kind_version` 2, third review), and Phase 15 adds `columnar` to it.
18. **No new dependency** (`crc32c_append` of the existing `crc32c` crate streams CRCs).

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer
`Work-Item: phase-13a/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | `rizzdb-log` formats: `FileId`, `FileKind`, `FileRef`, names, envelope and small-file footer; manifest format 2 codec with every entry kind (incl. LSM `Tree`/`RunRef`, derived) and the decode rules, `AnyManifest`, `newest_valid_manifest` over both formats; proptests. New files `files.rs`, `manifest.rs` | Exit criterion 1; codec rows of the test plan | — | Reviewed | e83011d, e934256 |
| 2 | `rizzdb-log` components: `CatalogHistory` (`history.rs`); system file codec; streaming `TableFileWriter`/`TableFileReader` with the chunk contract and `max_buffered` (`components.rs`) | Exit criterion 9; history and table-file tests | 1 | Reviewed | 96f1eb6, 6ad7151 |
| 3 | `Checkpointer` v2: current `ManifestV2`, `allocate` with lease extension, `install`, `RetireQueue`, `cleanup` (retired, manifests, P0 files, segments by `min_replay_from`), bootstrap in format 2, extended `holds_data`; `write`/`write_from` as full-state wrappers; crash-at-every-op unit tests with synthetic components (`checkpoint.rs`) | Exit criteria 7 (lease part), 8 | 1, 2 | Reviewed | cf51619, 6ad7151 |
| 4 | Recovery v2 driver: `plan` (both formats, `newer_manifest_exists`, `newer_files`, system load, upgrade synthesis), segment-iterator replay with history and meta checks, `ReplayTarget`, `InvalidRecordPolicy` and `Truncation`, `finish` (side file, newest-first quarantine, fresh segment, orphan cleanup), commit-context `validate`; `DurableState` as `ReplayTarget`; `MirroredDurable` ported; test-only format 1 manifest writer and `FixtureBuilder` (`recovery.rs`, `wal.rs` iterator, `lib.rs`, `testing.rs`) | Exit criteria 4, 5 at log level; `rizzdb-log` tests pass | 3 | Reviewed | b277c8e, ded1783 |
| 5a | Engine checkpoint v2 (`rizzdb-txn`): trait durability methods (`component`, `begin_checkpoint`, `write_checkpoint`, `installed`), `Applied`/`Prev` from `Txn::prepare` (`WriteOp` gains `prev_len`), dirty tracking with `needs_write`, checkpoint-run and manifest mutexes, carry-forward (`written_at`), incremental catalog history, lock-rank debug assertion, derived entries; reference and columnar authorities write full-state files | Exit criterion 2; work-bound test | 4 | Reviewed | 3efa725, e5b86f4 |
| 5b | Engine recovery v2: authority `open` from components (streamed load), `ReplayTarget` over authorities (validation reads at `ts − 1`, `create_table`, apply with `prev`s), `end_replay`, re-persist, `finish`; `restore`/`finish_recovery`/`Opened::state` removed; `DurableConfig::invalid_record` surfaced | Exit criteria 3, 4, 5, 6 | 5a | Reviewed | 26b248d, dc76939 |
| 6 | Crash and upgrade campaign: recovery matrix on `FixtureBuilder` fixtures, checkpoint crash-at-every-op with second-recovery directory check and torn-newer case, stop-before crash test, P0 fixture upgrade tests, content-equality checks in the crash loop and interleaving tests (replacing byte equality), crash loop 20/20, process-kill 20/20, correctness run | Exit criteria 3, 5, 6, 7, 10 | 5b | Reviewed | e5cf868, 75c2fd4 |

**Parallelism.** Items 1–4 are sequential in `rizzdb-log` but touch different files after item 1
(2: `history.rs`, `components.rs`; 3: `checkpoint.rs`; 4: `recovery.rs`, `wal.rs`), so 2 and the
codec-independent half of 3 can be written in parallel once 1 is reviewed. 13b items 2 and 3
(new crate `rizzdb-lsm`, `rizzdb-column` additions) may run in parallel with 13a items 2–6: they
touch no 13a file and depend only on item 1's `FileRef` and envelope.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

**Item 1** (decided by agent judgment (delegated 2026-11-02)):

1. **Placement.** The format 1 `Manifest`, `manifest_name`/`parse_manifest_name`,
   `checkpoint_name`/`parse_checkpoint_name` and `newest_valid_manifest` moved to
   `rizzdb_log::manifest` (re-exported from `checkpoint` so existing paths keep working).
   `newest_valid_manifest` returns `AnyManifest`; until item 4 the P1 recovery path returns
   `Unsupported` for a format 2 manifest (unreachable: nothing writes one before item 3).
   `newest_valid_manifest` skips a manifest longer than 64 MiB without reading it.
2. **`ManifestV2::encode` returns `Result<Vec<u8>, String>`**: it refuses an entry without a file
   (review 13a-2.1) and every other in-memory rule, using the same rule function as
   `decode_checked`, so nothing `decode` would reject is ever written.
3. **`SystemEntry::file` is `Option<FileRef>`**, like `FullStateEntry::file`: the synthesized
   upgrade manifest has no system file either (`None` is never encoded).
4. **Canonical entry order:** system, then table entries (kinds 2 and 3, strictly ascending by
   table id), then derived entries; a table entry after a derived entry is invalid ("table entry
   after a derived entry"). The spec ordered entries within each group only; this makes the
   encoding of a manifest unique.
5. **Id 0 is invalid for every `FileRef`**, run files included (the spec states it for system and
   full-state entries; no file is ever named 0).
6. **`ComponentEdit` lives in `rizzdb_log::manifest`** with `apply(table, current) ->
   Result<TableComponent, String>`: it is pure entry logic shared by the engine (item 5a) and
   13b's `rizzdb-lsm`. Within one `AddL0Runs`, `rows` and `keys` list runs **oldest first** (13b's
   freeze order), so the newest ends up first in level 0. `apply` rejects a `Replace` with another
   table, with an LSM entry or over an LSM entry, a `RaiseReplayFrom` without an entry, and
   `AddL0Runs` on a full-state entry, and re-checks the entry's rules (for example a run's
   `max_ts` above the new `replay_from`). `LsmTree::default()` is one empty level 0.
7. **Envelope API** (`rizzdb_log::files`): `encode_header`/`check_header`, `SmallFooter`
   (`encode`/`decode`; the reserved bytes must be 0), `SmallFileWriter` (header, body appends with
   an incremental `body_crc`, footer, `sync`; it buffers nothing, item 2's `TableFileWriter`
   buffers), `open_small_file(vfs, names, kind, &FileRef)` (the checks in the spec's order, then
   `len == 16 + body_len + 32`) returning a `VerifiedSmallFile` with `read_body` (whole body,
   `body_crc` checked) and `read_body_at` plus `header_crc` for the streaming reader. Every
   failure is `CheckpointCorrupted { file, reason }` naming the check.
8. **Code review fixes** (Review log, item 1): an entry with an unknown **kind** is unsupported
   too, like an unknown `kind_version` (a CRC-valid unknown kind can only come from a newer
   binary); the framing of every entry is scanned for that before any other format 2 rule.
   `SmallFileWriter` is poisoned by a failed append; `open_small_file` takes the listing sorted
   (`binary_search`); `files()` yields `(FileKind, FileRef)`.

**Item 3** (decided by agent judgment (delegated 2026-11-02)):

1. The v2 checkpointer is added next to the P0 `Checkpointer` as `CheckpointerV2`/`bootstrap_v2`,
   not wired into `Durable::create`: recovery cannot open format 2 before item 4, which switches
   `create`, ports `MirroredDurable`, removes the P0 writer and renames.
2. `write`/`write_from` take a `FullStateFiles` encoder (system file, streaming table file)
   because the codecs are item 2's; item 4 implements it with item 2's writers. Tests use
   synthetic encoders.
3. `bootstrap_v2` encodes the empty system body (`replay_from` 0, `next_txn_id` 0, count 0)
   itself; item 2's decoder must accept it.
4. "Not found" on remove is detected by re-listing (`Error::Io` carries no kind).
5. A removed retired file whose following `sync_dir` did not happen (another removal failed)
   stays queued, as the spec's retire rule requires.
6. Files of a failed install whose manifest could not be removed are never deleted at runtime
   (dropped from the retire queue); the next recovery's orphan scan deletes them.
7. The upgrade's first install sets `next_file_id = max(synthesized, next id + FILE_ID_LEASE)`.
8. `remove_orphans` skips ids this checkpointer handed out, so it is safe even with writers in
   flight; install records new-file bytes per kind.
9. **Code review fix:** a checkpointer knows its current manifest is durable only after it wrote
   and synced it (bootstrap or an install). `recovered` starts with `durable = false` (the chosen
   manifest may be readable but not durable, P0 rule), so `cleanup` and `remove_orphans` delete
   nothing before recovery's first install. The full-state wrappers' no-op test ("current
   manifest at `visible_ts`") checks the lease mode instead, so only an upgrade's synthesized
   manifest forces a write.

**Item 2** (decided by agent judgment (delegated 2026-11-02)):

1. **`CatalogHistory::from_meta` returns `Result<Self, String>`**: it pushes the synthesized
   records through `push`, so a format 1 meta whose catalog is not a valid DDL sequence (two
   objects at one timestamp, an object after `visible_ts`, `catalog_version` not the DDL count)
   is an error instead of a silently wrong history. `push` validates with `validate_meta` against
   the catalog after the last record seen at `commit_ts − 1`, so commit records may fill the gaps.
   The history keeps the current catalog next to the records (derived, O(1) `table_at`); the
   catalog at `ts` is that catalog restricted to objects created at or before `ts` (P1 DDL only
   creates). `meta_at(ts)` sets `visible_ts = ts`. Added helpers: `records_through(ts)`,
   `record_at(ts)` (replay's "catalog record equals the history's"), `last_ts()`.
2. **System file API** (`rizzdb_log::components`): `encode_system_body`/`decode_system_body`
   (pure), `write_system_file(vfs, id, replay_from, next_txn_id, &history) -> FileRef` (writes the
   records with `commit_ts ≤ replay_from`, a prefix of the history) and
   `read_system_file(vfs, names, &FileRef, checkpoint_ts) -> SystemFile { replay_from,
   next_txn_id, history }`. Decode also rejects a commit record in the body and an impossible
   footer `count` before looping.
3. **`TableFileWriter`**: `new(vfs, id, TableFileHeader { table, created_at, written_at,
   next_sequence })` (rejects `created_at > written_at` before creating the file),
   `push_chunk(&RowChunk) -> Option<RowId>` (the next chunk's start, `None` after the last
   chunk), `push_all(|resume_after| next_chunk)`, `resume_after()`, `is_done()`, `rows()`,
   `max_buffered()`, `finish() -> FileRef` (fails unless the last chunk was pushed). The chunk
   contract adds to Phase 10's rules: rows after the chunk's start (the previous resume point),
   partition 0, `sequence < next_sequence` (all three are decode rules, so a file the reader
   would reject is never finished). Every error poisons the writer. `CheckpointStats` is item 3's:
   the writer exposes `max_buffered()` (encoded bytes, at most `WRITE_BUFFER` (1 MiB) plus one
   row, exit criterion 9) for the checkpointer to record.
4. **`TableFileReader::open(vfs, names, &FullStateEntry, &TableDef, created_at)`** checks the
   body's fixed fields against the entry and the catalog (table id, `created_at`, `created_at ≤
   written_at ≤ replay_from`, `next_sequence ≤` the entry's, a count that fits the body) and
   `next_row()` checks every row (order, partition, sequence, lifetime, `TableDef::check_row`);
   the count, exact body length and body CRC are checked before `next_row` returns `None`.
   Primary-key uniqueness is left to the loading authority (it needs every key). A row cut by a
   slice boundary is completed from the next slice; a partial row above `MAX_RECORD` is corrupt.

**Item 4** (decided by agent judgment (delegated 2026-11-02)):

1. **P0 writer removed, v2 renamed, `create` switched** (item 3's note 1): the format 1
   `Checkpointer`, its bootstrap and the chunked P0 encoder are gone; `CheckpointerV2` and
   `bootstrap_v2` are now `Checkpointer` and `bootstrap`; `Durable::create` writes `<1>.sys` and
   `MANIFEST-1` in format 2. `load_checkpoint`, `CHECKPOINT_MAGIC` and the format 1 manifest
   decoder stay for the upgrade; the P0 writers are test-only (`rizzdb_log::testing::
   write_p0_checkpoint`, `write_manifest_v1`). `write`/`write_from` use `ComponentFileWriters`
   (item 2's system file, from `CatalogHistory::from_meta(header)` until 5a keeps the history
   incrementally, and `TableFileWriter`); `write_with`/`write_from_with` take an encoder (tests).
2. **Transitional engine path until 5a/5b:** `Durable::open` keeps `Opened { durable,
   checkpointer, state }` and drives `plan` → `FullStateTarget::open` → pre-replay lease →
   `replay` → re-persist (`Checkpointer::write`) → `finish` (`recovery::recover_full_state`,
   shared with `MirroredDurable`), so `rizzdb-txn` is unchanged except its tests: the engine
   opens format 2 databases from a full state and checkpoints every table through the
   full-state wrapper (no carry-forward before 5a). `Durable::from_recovered(meta, wal, report)`
   is the constructor 5b uses. The byte-equality checks (`rizzdb-txn` `tests/checkpoint.rs`,
   the bench crash loop) became content equality (`testing::manifest_state`; the crash loop also
   checks the manifest and its files are durable); the crash loop's seed moved from 22 to 1
   (operation counts changed); the write-amplification experiment counts id-named files.
3. **`DurableState` as `ReplayTarget`** is the wrapper `recovery::FullStateTarget` (the state
   plus each table's `replay_from`): a state loaded from components at different points has no
   single `visible_ts`. Its `validate` is `DurableState::validate`'s row part restricted to the
   tables with `replay_from < ts` (`validate_rows`, which also returns the `prev`s), so the
   commit-context rules (review 13a-3) are literally the same code.
4. **Pre-replay lease only when replay reads record bytes** (`RecoveryPlan::replay_bytes`: the
   bytes after the headers of the segments replay reads; `pre_replay_lease(spill_unit)` returns
   `None` for 0 and on the upgrade path): a clean reopen writes nothing (P0 idempotence, the
   existing "second open changes nothing" tests). The extension counts as a manifest this
   recovery wrote for `finish`'s cleanup: it makes the chosen state durable, and the files it
   names were synced before the chosen manifest was created. `spill_unit` is `None` in 13a.
5. **`plan` does step 2's catalog checks** once for every caller: every table of the history at
   `checkpoint_ts` has an entry with `replay_from ≥ created_at`, every entry is such a table,
   and derived entries match the history's projections and indexes in both directions.
6. **Replay bookkeeping:** one running meta (catalog at `ts − 1`) instead of `meta_at` per
   record; `next_txn_id` is raised for every replayed commit, `next_sequence` only for applied
   mutations (spec); a commit record at `ts ≤ checkpoint_ts` where the history has a catalog
   record fails ("commit record where the system component has a catalog record").
7. **Operator option details:** the loss scan reads the rest of the stopping segment from its
   decoded entries and later segments by frames only (`WalReader::count_remaining_frames`);
   `Replayed::lost_segment` is where the quarantine starts. The side file is `NXLOST\0\x01`,
   `first_lost`, `last_lost`, `records_lost`, `record`, `rule`, crc32c; a pending report that
   does not decode (a crash while writing it, before any rename) is removed by `finish`; `k` is
   the smallest unused over `.report` and `.done`. `RecoveryReport::truncated` prefers a pending
   side file's content (the original loss) over the replay's. `RecoveryReport::lost_files` lists
   `.done` reports and `lost-*.wal` segments. `finish` refuses to quarantine without a manifest
   this recovery wrote (the state at `first_lost − 1` must be durable first).
8. **Orphans:** when recovery may not delete (no manifest written, or a newer manifest), the
   would-be orphans are reported in `orphans_kept` (`Checkpointer::orphans()` lists without
   deleting). "The next recovery deletes them" holds for the next recovery that writes a
   manifest (P0 rule). A file at or above the chosen `next_file_id` is reported and left by the
   recovery that finds it; its lease starts above that file, so the next recovery that writes a
   manifest deletes it as an ordinary orphan (one restart of inspection, as the torn manifest).
9. **Smaller API decisions:** `RecoveryPlan::upgrading()` is fixed at plan time (`legacy` is
   taken by the loader); `RecoveryReport` also has `lost_files` and `spill_lease_exhausted`
   (always 0 in 13a); `DurableConfig::invalid_record` exists at log level (the engine's
   `EngineConfig::durable` carries it; 5b wires it into `Engine::open`); `finish` reports its
   cleanup as `RecoveryCleanup` to the checkpointer's probe (`Checkpointer::take_probe`); the WAL
   reader is `wal::WalReader` (`next_segment`), `read_wal` collects it.
10. **Code review fixes** (Review log, item 4; decided by agent judgment (delegated
    2026-11-02)): the full-state wrappers' no-op test requires **every** component at
    `visible_ts` (`checkpoint_ts == ts` and `min_replay_from() == ts`), so a recovery ending at
    the system point still re-persists lagging tables; `finish` no longer trusts
    `wrote_manifest` for the quarantine but requires the checkpointer's current manifest to be
    durable (`Checkpointer::is_durable`) with `min_replay_from() ≥ visible_ts`
    (`wrote_manifest` still gates the orphan cleanup); the orphan scan is bounded by the chosen
    manifest's `next_file_id` too (kept by the checkpointer from its construction), so a file
    at or above it is reported and left by the recovery that finds it even after the pre-replay
    lease raised `next_file_id`. The spec's one-time hand check was performed on the item 4
    engine: with the checkpoint pin dropped before the chunk reads,
    `commits_between_checkpoint_chunks` (content equality) fails.

**Item 5a** (decided by agent judgment (delegated 2026-11-02)):

1. **Trait and types** (`rizzdb_txn::authority`): `Applied`/`Prev`, `CheckpointTicket` (`token`
   is 0 for full-state authorities), `ComponentFiles` and the durability methods as specified;
   `ComponentEdit`, `TableComponent` and `FullStateEntry` are re-exported from
   `rizzdb_log::manifest`. `end_replay` is 5b's (it replaces `finish_recovery`). Both
   authorities share `DurableComponent` (installed entry in a rank-7 `std` mutex, O(1) holds;
   `last_mutation_ts` set by `apply` for a non-empty slice) and `write_full_state` (allocate
   first, then `TableFileWriter` over `scan_chunk` at the pin in chunks of `work_batch`).
2. **`ComponentFiles`** also runs the test-only checkpoint hook before every chunk read
   (`before_read`) and collects the writers' `max_buffered` for `CheckpointStats`; the
   engine retires its `created` ids when the checkpoint fails before the install completes.
3. **`Applied::prev`:** `WriteOp::Update(row, prev_len)` and `WriteOp::Delete(key,
   prev_len)`; the length comes from the committed row the transaction read (an own update
   carries it over, an own insert has none). `Txn::prepare` builds `OwnedPrev`s (a key clone
   per update or delete, outside the commit section); `Store::apply_commit(record, prevs)`
   borrows them as `Prev`s. The reference authority asserts length and key against its chain
   in debug builds when its apply checks are on.
4. **Incremental catalog history** lives in `CommitSection::history` (`Arc`, `make_mut` +
   `push` after each DDL's WAL write). `DurableMeta` keeps its catalog maps (the "`CatalogView`
   over the history" refactor of `rizzdb-log` is not needed for the O(DDL) goal; the capture
   clones the meta as Phase 10 did). Until 5b the engine seeds the history at open with
   `CatalogHistory::from_meta` (exact for P1's create-only DDL).
5. **Install** (`EngineInner::write_and_install`): the next manifest is built from the current
   one's entries with each table's edit (`RaiseReplayFrom` for clean tickets), the system entry
   at `C` and derived entries from the header; the release-mode install assertion is
   `check_full_state_file` (a full-state entry's file is in the current manifest or was
   created by this checkpoint), named after the next manifest. The no-op test also requires the
   current manifest's system entry to have a file (an upgrade's synthesized manifest).
6. **Transitional open until 5b:** each authority's component is the recovered checkpointer's
   current entry for its table and `last_mutation_ts` starts at 0 (exact: recovery re-persists
   whenever it replayed anything, so an entry below `visible_ts` has no later mutation).
7. **Lock ranks:** `locks::rank` constants; the timed helpers push the class rank
   (`LockClass::rank`: commit 4, store 5, authority 7, projection and index root cells 9,
   registry and subscription 10); `locks::ranked` records the untimed checkpoint-run (1), GC
   (2), maintenance (3, at `maintain_one`, `maintain_blocking`, `rewrite_projection`), manifest
   (6) and component-cell (7) mutexes. Debug builds only, not under loom. `lock_manifest`
   additionally asserts that no commit, store or authority rank is held (review 13a-8). The
   GC passes' `try_lock` of maintenance mutexes are not ranked (non-blocking).
8. **Test harness change:** the checkpoint WAL-interleaving test (`tests/checkpoint.rs`)
   runs its hook commit on a scoped thread and waits for it: the file operation it
   interrupts may be an install under the manifest mutex, which a committing thread never
   holds (the rank check caught the same-thread commit).

**Item 5b** (decided by agent judgment (delegated 2026-11-02)):

1. **Driver** (`rizzdb_txn::recovery`): `open` runs `plan` → `EngineReplay::open` (every table's
   authority from its component) → `extend_lease_before_replay` → `replay` (policy
   `EngineConfig::durable.invalid_record`) → `end_replay` → re-persist → `finish` →
   `EngineInner::from_parts`. `Durable::open` and `Opened` are gone (`Opened::state` with them);
   `MirroredDurable::open` calls the full-state driver directly and gains `checkpointer()` and
   `into_parts()` for `rizzdb-log`'s tests. `Engine::recovery_report()` exposes the report;
   `rizzdb_txn` re-exports `InvalidRecordPolicy` and `Truncation`.
2. **One row-rule implementation:** `recovery::RowLookup` (`def`, `live` → `OwnedPrev`,
   `key_taken`, `supports_updates`) and `validate_commit_rows` are used by
   `DurableState::validate`, `FullStateTarget` and `EngineReplay`, so the engine's verdicts are
   literally the log's **for the reference authority**; for a table of the columnar test
   authority the engine additionally rejects updates and deletes (below), which `MirroredDurable`
   and the model (`model_at`) accept, so their verdicts differ there (code review of item 5b).
   Added rule (the storage-kind rule of 13a): an update or delete of a row
   of a table whose authority does not support updates (the columnar test authority) is a
   row-level violation ("update or delete of a row of an insert-only table"), so the policy
   decides instead of the append-only authority's `unreachable!`.
3. **Validation reads** are at the authority's `applied_through`, which is the table's state at
   `ts − 1` (every replayed record below `ts` touching it was applied, none above): replay
   applies only the records touching a table, so `applied_through` lags `ts − 1` and a read at
   `ts − 1` would be outside the coverage the authorities assert. `end_replay` then sets coverage
   to `[visible_ts, visible_ts]`. Both authorities' `apply` raises `next_sequence` with
   `fetch_max(sequence + 1)` (ADR-0018's "above every replayed `RowId`"; a no-op at runtime).
4. **Open:** `EngineInner::open_authority` (next to `new_authority`, the only places naming
   authority types) builds the authority for a full-state entry with `opened_at(replay_from)`
   and streams rows with the crate-private `load_row` (a repeated `RowId` or primary key →
   `CheckpointCorrupted` naming the file); an upgraded P0 table takes its rows from `legacy`; an
   LSM entry → `Unsupported` "table <name> is stored as an LSM tree". A replayed `CreateTable`
   (`kind_version` 1) gets `new_authority` with the configured kind and no component.
5. **Re-persist** is the engine checkpoint's write-and-install (now a free function shared with
   `checkpoint()`) over a capture built from the recovered authorities (`pin: None`: nothing runs
   before the engine starts), installed whenever it is needed (replayed, torn, upgraded or
   truncated) without the runtime no-op test: dirty tables are written, clean ones carried
   forward, every component ends at `visible_ts`. `RecoveryReport::checkpointed` is that
   condition.
6. **Catalog history:** the plan's history as extended by replay becomes `CommitSection::history`
   and the store's catalog is built from its records (their versions and timestamps);
   `CatalogHistory::from_meta` is no longer used by the engine (only the format 1 upgrade in
   `plan`), so open cannot fail after recovery changed the directory (5a review, finding 4).

**Item 6** (decided by agent judgment (delegated 2026-11-02)):

1. **Where the campaign lives.** The log-level matrix, stop-before, lease and upgrade crash tests
   of item 4 (`rizzdb-log/tests/recovery_v2.rs`) and the checkpointer crash tests of item 3 were
   already complete; item 6 extends the **engine-level** tests (`rizzdb-txn/tests/recovery_v2.rs`,
   `checkpoint.rs`, `carry_forward.rs`) and the bench crash loop rather than duplicating them.
2. **"Second recovery" means the next recovery that writes a manifest** (item 4, note 8): a
   recovery that writes none deletes nothing. Every engine crash-at-every-operation test
   therefore commits one row after the crashed recovery and reopens; that recovery must
   re-persist, keep no orphan, leave exactly the referenced files, the manifest, the fresh
   segment (and listed-only `lost-*` files), and its components must decode to the engine's
   state. The idempotence check (a second plain reopen writes nothing) stays before it.
3. **Torn-newer case** is detected per crash point of the checkpoint/WAL interleaving (a
   `MANIFEST-*` numbered above the one `newest_valid_manifest` chooses); the test asserts that
   such points occur (8 of 278, all with kept orphans), that the first recovery deletes nothing
   and keeps the newer manifest, and that the next one deletes every kept orphan.
4. **Lease extension at runtime** is reached without 1 024 allocations: a reopen that replays
   nothing writes no manifest, so its checkpointer's first id is the chosen `next_file_id` and
   the first checkpoint extends the lease (test `a_lease_extending_checkpoint_crashed_at_every_operation`).
5. **Crash-loop harness fix** (75c2fd4): `checkpoint_holds` read the live `SimVfs`, whose halt
   budget counted the check's own reads (seed 5: the halt fell inside the checkpoint's cleanup,
   errors ignored, so the checkpoint succeeded; seeds 6 and 10: budget was left after the
   checkpoint and the check's reads used it up); `crash --iterations 20` failed at seeds 5, 6 and 10
   with "checkpoint differs" (`manifest_state`: halted). It now reads `vfs.crash(0)`, the
   durable state the manifest and its files must be in. Not an engine defect. The CI crash
   loop's seed moved from 1 to 6 (seed 1 lost the `A + 1` path).
6. The crash loop also checks every re-persisting recovery like a checkpoint (content equality
   and durability of the manifest and its files; `CrashStats::repersists`).

## Results (item 6; exit criteria)

Commands and logs on `main`; harness HEADs as stated (`git rev-parse HEAD` recorded in each log).

| Run | HEAD | Result |
| --- | --- | --- |
| Crash loop `rizzdb-experiment crash --iterations 20 --seed S`, `release-checked`, 20 000 rows, projection and index checked after every recovery, content equality after every checkpoint and re-persist | c534025 | **20/20 for each of seeds 1–10** (200 recoveries): 191 at the last acknowledged commit, 9 including the in-flight one; 6 997–10 593 commits, 11–31 checkpoints and 700–2 008 interleaved commits per seed; every recovery re-persisted (`repersists` 20). About 3 s per run |
| Process-kill `process_kill_keeps_acknowledged_commits` (20 `SIGKILL`s on `StdVfs`, projection and index checked) | c534025 | **20/20**, debug and `--release`, default seed and `RIZZDB_SEED` 1, 2, 3; 1.6–1.9 s per run |
| Correctness `rizzdb-experiment correctness --rows 1000000 --seconds 600 --commit-rate 2000`, `release-checked`, shadow validator | e5cf868 (later commits change recovery and test harnesses only; this run never reopens) | 1 165 892 commits, 5 200 292 rows written, 19 checkpoints, 31 conflicts; shadow oracle 19 861 observations, **0 divergences**, exit 0; 0 `fetch_fallbacks`; forced column executions 8 050 answered, 0 refused; index 5 947 answered, 65 refused during the 9 requested rebuilds (as Phase 11). RSS 2 253 MiB (63 s) → 2 859 MiB (544 s), max 3 093 MiB: the Phase 11 trend, unchanged |
| Full suite and DoD (`cargo nextest run --workspace` and the rest of the definition of done) | c534025 | 553 tests pass (76–103 s; the slower run shared the machine with the correctness run) |

Crash-point coverage of the engine-level campaign (debug, single run):

| Test | Crash points | Time |
| --- | --- | --- |
| `engine_recovery_crash_at_every_operation` (all 8 matrix cases, then the manifest-writing recovery and directory check) | 668 | 2.7 s |
| `crash_at_every_operation_of_a_checkpoint_wal_interleaving` (3 tables of which 1 idle, a projection, an index, `work_batch` 2, 256-byte segments, a commit and a GC before every chunk read and file operation) | 278 (8 with a newer manifest) | 2.1 s |
| `stop_before_crash_at_every_operation_through_the_engine` (2 crash seeds each; `Fail`: 195 `WalCorrupted`, 25 opened truncated) | 110 × 2 | 1.3 s |
| `upgrade_crash_at_every_operation_through_the_engine` (both P0 shapes; format 1 or 2 checked at every point) | every operation of both upgrades | 0.8 s |
| `a_lease_extending_checkpoint_crashed_at_every_operation` | 25 | 0.1 s |
| `a_failed_sync_during_recovery_leaves_a_reopenable_directory` (5b review) | every `sync_dir` of a recovery + a manifest sync | < 0.1 s |

Exit criteria: 1 — codec proptests and decode-rule tests (item 1); 2 — `carry_forward.rs`
(item 5a); 3 — the log- and engine-level matrices with crashes at every operation; 4 —
`row_level_violations_fail_naming_the_mutation`, `engine_replay_validates_against_the_authorities`,
the commit-context tests; 5 — the stop-before tests at both levels (crash at every operation,
both policies, side-file reporting, distinct names); 6 — `a_p0_database_is_upgraded`,
`p0_databases_upgrade_through_the_engine` (representations rebuilt) and the upgrade crash tests;
7 — the exact-directory checks after every crash point above, the torn-newer case, the lease
tests (items 3, 4 and this item); 8 — the retention unit test (item 3); 9 — the 100 000-row
`max_buffered` test (item 2); 10 — the runs in the table above, every existing test passing.
The hand check "content equality fails with the checkpoint pin dropped" was done in item 4
(note 10).

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review 1 | 13a-1 (high) a carried-forward `.tbl` fails the `replay_from` equality check at the next open | Body field `written_at` with `written_at ≤ entry.replay_from`, file `next_sequence ≤` entry's; commit `commit_ts ≤ written_at`; test row |
| spec | agent review 1 | 13a-2 (high) a clean ticket for an entry without a file (idle upgraded P0 table, new empty table) carries a non-existent file | `component() -> Option`, `needs_write` forces dirty; install asserts every full-state entry names a written file; tests for both cases |
| spec | agent review 1 | 13a-3 (high) per-mutation validation loses the record's context (delete and reinsert of a key, two inserts of one key) | `validate(ts, &CommitRecord)` with `DurableState::validate`'s `removed`/`seen` logic; positive and negative tests |
| spec | agent review 1 | 13a-4 (high) `StopBefore` quarantine not crash-idempotent; name collisions; test expectation wrong | Durable `lost-<first_lost>.report` side file first; renames newest first with a `sync_dir` each; unique `lost-<first_lost>-<segment_ts>-<k>.wal`; exit criterion 5 and the test row corrected |
| spec | agent review 1 | 13a-5 (medium) files retired although `remove`/`sync_dir` failed; manifest numbering from `current.n` | Retire only after both succeed, else deletions suspended until a later install succeeds; numbers from the listing (ADR-0012) |
| spec | agent review 1 | 13a-6 (medium) recovery allocations could collide with orphans on disk before a durable lease covers them | Re-persist first installs a lease-extension manifest above the highest id on disk |
| spec | agent review 1 | 13a-7 (medium) the same recovery's cleanup could delete manifests numbered above the chosen one | `kept_manifests` fixed at plan time, never deleted by this process; ADR-0012 unchanged |
| spec | agent review 1 | 13a-8 (medium) `allocate` (a manifest write) could run under a store or authority lock | Rule and lock-order edge stated; debug lock-rank assertion in the timed helpers |
| spec | agent review 1 | 13a-9 (medium) the recovery matrix needs fixtures with components at different points | Test-only `FixtureBuilder` (`rizzdb-log::testing`), named in items 4 and 6 |
| spec | agent review 1 | 13a-10 (low) catalog history rebuilt from `DurableMeta` at each checkpoint | Kept incrementally in the commit section (`Arc<CatalogHistory>`, pushed per DDL); `CatalogView` over it |
| spec | agent review 2 | 13a-2.1 (high) the lease extension on the upgrade path durably writes a format 2 manifest whose synthesized entries have no files | No extension on the upgrade path (the synthesized `next_file_id` is already above disk); `FullStateEntry::file` is `Option` only in memory, `encode` refuses `None`, decode rule: every system and full-state entry has a `FileRef` with id ≥ 1; tests |
| spec | agent review 2 | 13a-2.2 (partial, old 5) a failed install whose manifest removal fails retired the attempt's files | Not retired; deletions suspended until a later install succeeds; test |
| spec | agent review 2 | 13a-2.3 (medium) `lost-*.report` names collide and are re-reported forever | `lost-<first_lost>-<k>.report`; an existing pending report is kept and completed; acknowledged by renaming to `.done`, then only listed |
| spec | agent review 2 | 13a-2.4 (medium) lease extension timing: after replay is too late for spills | Installed after `plan`, before replay, sized for the spills; never on the upgrade path; no other manifest mid-replay; exhaustion stops spilling |
| spec | agent review 2 | 13a-2.5 (medium) no edit adds L0 runs (13b spills and flushes) | `ComponentEdit::AddL0Runs` with its ordering rule; creates the entry for a table without one |
| spec | agent review 2 | 13a-2.6 (medium) `NotFound` on remove left files queued; install assertion debug-only | `NotFound` counts as removed (then `sync_dir`); the assertion is a release-mode `CheckpointCorrupted` |
| spec | agent review 2 | 13a-2.7 (low) lock ranks undefined | Total rank order with equal ranks only at 7 and 10; every mutex through the timed helpers |
| spec | agent review 2 | 13a-2.8 (low) the segment cap does not bound existing segments | Stated in replay step 3; checked and reported by 13b's 4× reopen run |
| spec | agent review 3 | 13a-3.3 (medium) upgrade path: `allocate` would extend a lease before any format 2 manifest exists | On the upgrade path ids are allocated in memory without a limit above every id on disk; no lease extension before the re-persist, whose manifest sets `next_file_id` above the highest id used |
| spec | agent review 3 | 13a-3.2 (medium) re-persist gating (shared with 13b-3.2) | 13b's storage work starts only after the re-persist install; tested in 13b |
| 1 | agent code review | (medium) `AddL0Runs` accepted `ts` below `replay_from` and runs outside `(replay_from, ts]` (`manifest.rs`, `ComponentEdit::apply`) | Rejected: `ts < replay_from`, a run with `max_ts > ts` or `min_ts ≤ replay_from`; tests per case — e934256 |
| 1 | agent code review | (medium) a CRC-valid manifest with an unknown format byte or `kind_version` was treated as invalid, so recovery fell back past a newer binary's manifest (`manifest.rs`, `AnyManifest::decode`) | `ManifestDecode { Valid, Invalid, Unsupported }`; unknown format byte, entry kind or `kind_version` → `newest_valid_manifest` fails with `Unsupported`; spec rule and ADR-0018 amendment 13; test — e934256 |
| 1 | agent code review | (low/medium) `SmallFileWriter` continued after a failed append and trusted its own length (`files.rs`) | Poisoned on an append error (`append`/`finish` fail); `finish` checks `len == 48 + body_len` after `sync`; `SimVfs` fault test — e934256 |
| 1 | agent code review | (low) `read_body_at` returned a short read silently (`files.rs`) | `CheckpointCorrupted` "body truncated"; test — e934256 |
| 1 | agent code review | (low) `files()` lost the file kind (`manifest.rs`) | Yields `(FileKind, FileRef)` (`ManifestV2` and `TableComponent`) — e934256 |
| 1 | agent code review | (low) `names.contains` is linear (`files.rs`, `open_small_file`) | `binary_search`; `names` must be sorted, as `Vfs::list` documents — e934256 |
| 1 | agent code review | (tests) no test for the 64 MiB skip; the bit-flip proptest never used large keys | `oversized_manifest_is_skipped_unread`; bit-flip/truncation proptest with `large = true` plus a fixed large-key manifest — e934256 |
| 4 | agent code review | (high, latent) the full-state no-op test compared only `checkpoint_ts` (`checkpoint.rs`, `write_from_with`): with a lagging table and recovery ending at the system point the re-persist wrote nothing, so a torn tail left its segment needed (next open: invalid frame) | No-op only if `min_replay_from() == ts` too; matrix cases "system ahead, WAL ending at the system point" and "lagging table, torn tail at the system point" (both failed before) — ded1783 |
| 4 | agent code review | (high, latent) `finish` trusted `wrote_manifest = leased \|\| checkpointed` for the quarantine (`recovery.rs`, `finish`): under `StopBefore` a lagging table's acknowledged records in the bad record's segment were quarantined and the next open failed | Quarantine requires a durable current manifest with `min_replay_from() ≥ visible_ts`; test `stop_before_repersists_a_lagging_table_before_the_quarantine` (failed before) — ded1783 |
| 4 | agent code review | (medium) `orphans()` bounded by `min(current.next_file_id, first_id)` deleted a file at or above the chosen `next_file_id` in the recovery that reported it (`checkpoint.rs`) | Also bounded by the chosen manifest's `next_file_id`; test `a_file_above_the_lease_is_left_by_the_recovery_that_finds_it`; the upgrade unit fixture synthesizes `next_file_id` above the disk as `plan` does — ded1783 |
| 4 | agent code review | (low) no record mixing an applied and a skipped table; the hand check of content equality with the pin dropped not recorded | Test `commit_context_with_a_skipped_table`; hand check performed and recorded (Implementation notes, item 4, note 10) — ded1783 |
| 5a | agent code review | (medium, tests) no test of a commit into a clean table between the checkpoint's capture and install, and the crash-at-every-operation interleaving had no carried table (`tests/checkpoint.rs`, `interleaving`) | Test `a_commit_into_a_carried_table_during_its_checkpoint_survives` (carried file id unchanged; crash → reopen → checkpoint → crash → reopen keeps every row); `interleaving()` has a second, always-clean table checked at every crash point — e5b86f4 |
| 5a | agent code review | (medium, tests) the failed-checkpoint test did not retry without a commit; no fault tests of a failed install, a `sync_dir` failure or a crash before the install (`tests/carry_forward.rs`) | Retry without a new commit (table rewritten, 20 rows); `FaultVfs` tests: manifest sync fails and removal succeeds, manifest stranded (removal fails; either manifest opens, the next recovery deletes the orphans), `sync_dir` failure, crash at the manifest's creation followed by reopen and the orphan scan (exact directory) — e5b86f4 |
| 5a | agent code review | (low) `CommitSection::push_history` deep-copies the history in the commit section while a checkpoint holds the captured `Arc` (`lib.rs`) | Accepted for P1 by agent judgment (delegated 2026-11-02): O(DDL records), bounded by the catalog, not rows; documented on the field; an append-only shared history is a later optimization if DDL volume grows — e5b86f4 |
| 5a | agent code review | (low) `from_durable` rebuilt the history with `CatalogHistory::from_meta`, which could fail after recovery changed the directory (`lib.rs`) | 5b takes the history from `plan`/`replay` (Implementation notes, item 5b, note 6) — 26b248d |
| 5b | agent code review | (medium) replay kept every superseded version until the first GC pass (`reference.rs` `apply`, `end_replay`) | `EngineReplay::end_replay` prunes every authority at `visible_ts` until `!more` before the re-persist (no pin exists yet); test `replay_leaves_no_superseded_versions` (version count = live rows; key index, live and retained bytes equal a checkpoint-then-reopen; failed before) — dc76939 |
| 5b | agent code review | (medium, tests) the `next_sequence` `fetch_max` at replay (`reference.rs`, `columnar.rs` `apply`) was covered only by a debug assertion | Release-safe test `replay_raises_the_sequence_above_every_replayed_row` for both authorities with a lagging entry `next_sequence` — dc76939 |
| 5b | agent code review | (low) implementation note 2 overstated the verdict equality; no `StopBefore` test stopping at an insert-only violation | Note 2 qualified; test `stop_before_at_an_insert_only_violation` with a hand-written `Truncation` — dc76939 |
| 5b | agent code review | (low) the pinless re-persist capture was a struct literal; a duplicate replayed `CreateTable` was only debug-asserted (`recovery.rs`) | `CheckpointCapture::for_recovery` (documented: sound only before the engine starts); duplicate `create_table` → `CheckpointCorrupted` naming the manifest in release builds — dc76939 |
| 5b | agent code review | (low) `AddL0Runs` "creating an entry for a table without one" conflicts with `check_entries`/`EngineReplay::open`, which iterate the catalog at `checkpoint_ts` | Recorded for 13b (its spec, "Open items carried from 13a"): entry creation only through a checkpoint install, as the round-3 fix for entry-less tables intends |
| 5b | agent code review | (low, tests) no fault test of a failed sync during the re-persist | `FaultVfs` test `a_failed_sync_during_recovery_leaves_a_reopenable_directory`: one failing `sync_dir` at every point of a recovery and a failing manifest sync, then the same directory reopens and the next manifest-writing recovery leaves exactly the needed files — dc76939 |
| 2–3 | agent code review | (medium) `CheckpointerV2::recovered` started with `durable = true`, so `cleanup()` and `remove_orphans()` could delete files before recovery's first install, while the chosen manifest may still not be durable (`checkpoint.rs`, `with`/`recovered`, `cleanup`, `remove_orphans`); nothing else found in items 2–3 | Enforced by type: every checkpointer but bootstrap's starts with `durable = false`, set only by `write_manifest`; the full-state no-op checks the lease mode; test `a_recovered_checkpointer_deletes_nothing_before_its_first_install` — 6ad7151 |
| 6 | agent code review | 1 (low) crash-loop commit range in the Results table (seed 8 has 6 997) | Range corrected |
| 6 | agent code review | 2 (low) note 5 said the halt always fell inside cleanup | Reworded: the check's own reads count against the halt budget |
| 6 | agent code review | 3 (low) `CheckpointCapture` fields settable anywhere in the crate | Fixed with 13b item 1 (private fields / runtime assertion) |

## Retro

- **Run the crash loop over several seeds at phase close, not only the CI seed.** The
  crash-loop harness bug (item 6, note 5) was invisible at seed 1 and failed 3 of 10 seeds:
  test checks that read a live `SimVfs` after an operation "succeeded" spend its halt budget.
  Checks of durable state should read a crash view.
- **Compare structure, not only contents, in recovery equivalence tests.** Every recovery test
  compared row contents, so the 5b review's finding (replay kept every superseded version until
  the first GC) went unnoticed; version counts and live/retained bytes against a
  checkpoint-then-reopen now catch it.
- **The `FixtureBuilder` (review 13a-9) paid for itself**: extending the matrix to every case
  under crashes, adding the insert-only `StopBefore` case and the lease fixture took minutes.
- **Spec wording for multi-step recovery checks should name the trigger**: "a second recovery
  leaves exactly…" needed implementation notes (item 4 note 8, item 6 note 2) to say "the next
  recovery that writes a manifest". Future specs: state such conditions in the test plan row.
- **Reviewing item N while item N+1 is implemented worked** with fixes folded in as a separate
  commit; it requires the implementer to keep the reviewer's commit separate and re-run the
  full DoD, which cost one extra DoD cycle.
