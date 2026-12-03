# Phase 13b — The LSM row-primary store

- **Status:** Implemented (2026-11-03; all work items reviewed; approved 2026-11-03, agent
  judgment; P1 delegated by the user 2026-11-02); amended with work item 9 (2026-11-03, agent judgment; one agent review round, Review log)
- **Plan section:** [P1 plan](../p1-plan.md), Phase 13 (second half; manifest v2 and recovery v2
  are [Phase 13a](phase-13a-manifest-v2-and-recovery-v2.md)); P1 exit criteria 1, 2 and 8 for
  row-primary tables; observation input to 4; exit criterion 5 (write amplification, work item
  9, added after item 8 missed it)
- **ADRs:** 0014 (LSM row store; accepted with this spec, amendments below); relies on 0018 as
  accepted by 13a (components, manifest, recovery v2), 0013 (authority trait, refined here),
  0017 and 0019 as amended by Phase 10, 0016 as amended by Phase 11 (memtable structures,
  single writer, root cells; quoted where used), 0020 (schema version in runs)
- **RFC:** [0001](../rfcs/0001-storage-engine.md) sections 8.2, 8.5, questions 1, 7, 10
- **Inputs:** 13a; specs of Phases 8–11; [Phase 10 results](../experiments/phase-10-results.md)
  and [Phase 11 results](../experiments/phase-11-results.md) (open items: `Commit` hold maxima of
  15–38 ms in every mode, unattributed; forced follower-registration tail without a fixed cap);
  `crates/rizzdb-column` (delta log), `crates/rizzdb-txn` (`authority.rs`, `reference.rs`,
  `synchronous.rs`, `root.rs`, `lib.rs`), `crates/rizzdb-bench`
- **Size:** L

## Goal and exit criteria

The row-primary authority becomes an **LSM tree implemented in RizzDB** (ADR-0014): a
synchronous memtable on the Phase 11 delta log, immutable sorted runs with Bloom filters and
block indexes named in the manifest, leveled compaction in bounded steps, a second LSM for the
primary key, a decoded-block cache, and flushes that are the table component's checkpoints. The
reference authority stays as the oracle and as an engine configuration. Tables hold more data
than memory.

1. **Differential (P1 exit criterion 1, row-primary part).** The model differential suites (row
   and query) pass with `RowStorage::Lsm` and LSM settings small enough that every history
   freezes, flushes and compacts (memtable 4 KiB, run target 8 KiB, L0 trigger 2, random
   `maintain_storage` steps); an LSM engine and a reference engine fed the same history return
   identical results for every operation (results, errors, `RowId`s).
2. **Authority equivalence.** A proptest drives an `LsmAuthority` and a `RefAuthority` with the
   same commits, freezes, flush and compaction steps, GC prunes and version horizons: every read
   (`get`, `get_by_key`, `key_owner`, `scan_chunk` with `max` 1–5, `scan_key_range`,
   `retained_values`) at every covered snapshot is equal, and `retained_bytes` and `live_bytes`
   are equal (below the bucket cap).
3. **Crash loop 20/20 with LSM tables** (`rizzdb-experiment crash --storage lsm`): flushes,
   compactions, lease extensions and checkpoints interleaved with commits and GC; and the
   **process-kill test 20/20** with LSM tables on a real directory.
4. **Crash at every operation.** A `SimVfs` crash at every operation index of a flush, a
   compaction (merge and trivial move), a GC compaction, a checkpoint with frozen memtables, a
   flush of a table created after the current manifest (which forces a checkpoint first), a
   recovery that spills during replay and installs the spills at its re-persist: recovery
   equals the model at the recovered `visible_ts`, every acknowledged commit is present, and a
   second recovery leaves exactly the referenced files (13a's directory check).
5. **Data at least 4× the memory budget (P1 exit criterion 2, row-primary part).** On `StdVfs`
   in a real directory, with `memory_budget = 64 MiB`: a load reaches at least 256 MiB of live
   encoded row data on disk (the authority's `live_bytes`; the results also report the run and
   WAL bytes on disk), a 5-minute mixed workload follows (single-row updates, inserts,
   deletes, point reads by key and by `RowId`, key ranges of 100, `RowId` scans), then a reopen
   and a full verification. Live heap (counting allocator) stays at or below `memory_budget +
   64 MiB` at every 1-second sample; every read returns the expected row (digest check, below); run metadata stays ≤ `memory_budget / 4`; the same heap bound holds during
   the reopen's replay (segment size capped by the budget).
6. **No I/O in the commit section but the WAL** (asserted in every debug test run by the
   checking `Vfs` wrapper), and **the lock-hold invariant**: `tests/work_bound.rs` with LSM
   tables asserts `max_work ≤ 1 024` for every class but `Commit`, including the new `Lsm`
   class, and that every commit-section step of the LSM (freeze, memtable run-merge install)
   stays within its bound.
7. **Loom models** of the new publication protocols pass, each with its must-fail check done
   once by hand.
8. **Latency run with LSM tables** (`rizzdb-experiment latency --storage lsm`, the L1 workload,
   `SimVfs`, 60 s, three runs): p99.9 hold ≤ 1 ms for every class but `Commit`; single-row
   `commit()` p99 ≤ 5 ms; and the `Commit` hold maxima attributed with the run's own evidence
   (commit-section anatomy, below) and fixed if their cause is engine or `SimVfs` code. **Every
   latency run records its WAL segment size** (the LSM cap lowers it), and LSM and reference runs
   are compared only at equal segment sizes (review 13b-2.6); a reopen with segments larger than
   the cap (written before it applied) is reported with its replay heap peak.
9. **Measurements recorded** in `docs/archive/experiments/phase-13-results.md`: point reads by key and by
   `RowId`, `RowId` ranges and key ranges, LSM against the reference authority (ADR-0014's
   consequence), with read amplification (blocks read per lookup), Bloom false-positive rate,
   cache hit rate, write amplification (bytes written to runs per byte of WAL), and stall time.
10. **No regression (P1 exit criterion 8):** with `RowStorage::Lsm` as the default, every
    existing test passes in what it asserts (tests that assert reference-specific physical
    counters pin `RowStorage::Reference`, listed in the implementation notes), the 10-minute
    correctness run shows 0 divergences; a P0 or 13a database opens with its existing tables on the
    reference authority (full-state files) and new tables as LSM tables, and such **mixed
    databases** pass the differential suites and the crash tests. A CI job runs the whole workspace
    test suite, threaded stress tests included, with tiny LSM settings (`RIZZDB_LSM_TINY=1`).
11. **Write amplification with checkpoints (P1 exit criterion 5; work item 9).** The item 8
    latency run with LSM tables and its 10-s harness checkpoints (`rizzdb-experiment latency
    --seconds 600 --storage lsm`, `LsmConfig::standard()`, release, three runs): the
    **debt-inclusive** (WAL + component files + manifests) / logical bytes (the work the window
    left owed added, below) ≤ 10 × the WAL-only figure in every run; item 8's 60-s command re-run
    and reported with both figures, the item 8 binary at 600 s as the before figure, and the rate
    and size dependence reported (one run at 100 commits/s, one at 2 M rows; no target; see
    "Write amplification with checkpoints" for why the 600-s debt-inclusive figure decides).

## Scope

**In:** the `rizzdb-lsm` crate (key encoding, run format, Bloom filter with an in-house XXH64,
block cache, key log, levels, read paths, flush and compaction); delta-log read additions in
`rizzdb-column`; `LsmAuthority` in `rizzdb-txn` with its root, writer, freeze, flush-as-checkpoint,
retained and live bytes; fallible authority reads; storage tasks, write stalls, the flushing
rule; mixed databases (full-state and LSM tables); `RowStorage` and `LsmConfig`; the checking
`Vfs`; crash, differential, memory and latency runs; the Phase 11 `Commit`-maxima open item.

**Out:**

- Persisted projections and indexes (Phase 14); over LSM tables they are still rebuilt after
  recovery (scanning the LSM through `scan_chunk`), and they are in memory: the 4× memory run has
  none (P1 exit criterion 2 is about the authority's data; Phase 14 persists the
  representations).
- Column-primary tables and their use of the key LSM (Phase 15; the key tree here is written so
  15 can reuse it: it maps keys to `RowId`s, not to row images).
- Compression of blocks, prefix compression of keys, prefix Bloom filters (RFC 8.2 lists them as
  read mitigations; measured first, Phase 17).
- Group commit (off), direct I/O and `mmap` (ADR-0018: buffered I/O only).
- Multiple partitions (partition 0 only, RFC section 7).
- **Conversion between component kinds, in either direction** (decided with the second review,
  agent judgment): existing full-state tables (13a databases, upgraded P0 tables) stay on the
  reference authority; only tables created with `RowStorage::Lsm` are LSM tables. Converting
  existing tables is deferred to a later phase or P2 and listed for the P1 joint review. Opening a
  database with LSM tables with `RowStorage::Reference` fails with `Unsupported`.

## References studied

- LevelDB `doc/table_format.md`, `table/block_builder.cc`, `table/format.cc` (blocks with a
  trailer CRC, index of last keys, footer with handles and a magic): the run layout, without
  restart points and compression.
- LevelDB `util/bloom.cc` (double hashing, `k = bits_per_key × ln 2`, `k` stored in the
  filter): the Bloom filter; RizzDB keeps one filter per run, not per 2 KiB of data.
- LevelDB `db/version_set.cc` (`Finalize` scores, `PickCompaction`, `compact_pointer_`,
  `SetupOtherInputs`, `IsTrivialMove`, `MaxBytesForLevel`) and `db/db_impl.cc`
  (`DoCompactionWork`: drop rules against `smallest_snapshot` and `IsBaseLevelForKey`;
  `MakeRoomForWrite`: slowdown and stop triggers; `RemoveObsoleteFiles`): leveled compaction,
  the version-horizon drop rule (the horizon plays `smallest_snapshot`), write stalls,
  deletion of unreferenced files.
- LevelDB `util/cache.cc` (sharded LRU with charges): the block cache.
- TiKV `src/server/gc_worker/compaction_filter.rs` (MVCC garbage dropped during compaction below
  the GC safe point, with a check that no older version survives elsewhere): the same rule,
  confirming the base-level condition for tombstones.
- XXH64 specification (`xxHash/doc/xxhash_spec.md`, public; test vectors from it): the Bloom
  hash.

## Design

### Overview and crate layout

| Part | Crate, module | Notes |
| --- | --- | --- |
| Key encoding, XXH64, Bloom filter | `rizzdb-lsm`: `key.rs`, `hash.rs`, `bloom.rs` | in-house, persisted formats |
| Run writer and reader, `RunHandle` | `rizzdb-lsm`: `run.rs` | format below; per-block CRC |
| Block cache | `rizzdb-lsm`: `cache.rs` | data blocks only |
| Key log (memtable of the key tree) | `rizzdb-lsm`: `keylog.rs` | the delta log's discipline for byte keys |
| Row memtable | `rizzdb-column` delta log (Phase 11) + read additions in `view.rs` | `DeltaWriter` over an empty segment projecting every column |
| Levels, `Version`, read and merge iterators | `rizzdb-lsm`: `version.rs`, `iter.rs` | |
| Flush and compaction (planning, steps, GC rules) | `rizzdb-lsm`: `flush.rs`, `compact.rs` | pure: files in, files out |
| `LsmAuthority` (root, writer, freeze, durability, retained bytes) | `rizzdb-txn`: `lsm.rs` | implements `Authority` |
| Storage tasks, stalls, checking `Vfs` | `rizzdb-txn`: `storage.rs`, `checked_vfs.rs` | |

`rizzdb-lsm` depends on `rizzdb-core`, `rizzdb-log` (`Vfs`, codec, `FileId`/`FileRef`/envelope,
`RetireQueue`) and `rizzdb-column` (delta log). It knows no transactions, locks or pins: it reads
immutable files and memtable roots and writes files; the authority in `rizzdb-txn` owns
publication and horizons.

Each table has two **trees** in one authority component: the **row tree** (`RowId → row image`,
versioned) and the **key tree** (`primary key → RowId`, versioned; ADR-0014). Both have a memtable
and levels L0–L6; they are frozen, flushed and published together, and compacted independently.

### Entries and key encoding

An entry is `(key bytes, commit_ts) → value`, where the value is a **put** or a **tombstone**.
Entries sort by key ascending, then `commit_ts` **descending** (newest first), so "the newest
entry of `k` at or below `T`" is the first entry at or after the position `(k, T)`.

| Tree | Key bytes | Put value | Written at |
| --- | --- | --- | --- |
| row | `RowId.sequence` as 8 bytes big-endian (partition 0 only) | the row (`put_row` encoding) | every put and delete |
| key | the primary key, order-preserving (below) | `RowId.sequence` (u64 LE) | insert (put), delete (tombstone, with the key from `Applied::prev`); not at updates (the key is unchanged, `PrimaryKeyChanged` forbids otherwise) |

**Primary-key encoding** (`rizzdb_lsm::key::encode_pk`; one table has one PK type, so no type tag
is needed): `Int64` → 8 bytes big-endian of `(v as u64) ^ (1 << 63)`; `Bool` → one byte 0 or 1;
`Text` → its UTF-8 bytes (byte order is code-point order, which is `Value`'s text order, ADR
0010). Byte comparison of encodings equals `Value` comparison (proptest). PK values are not
`NULL` (ADR-0010 schema rule).

### Memtable (ADR-0016 structures, single writer)

```rust
// rizzdb-txn::lsm
struct MemWriter {
    rows: rizzdb_column::DeltaWriter,     // over Segment::build(no rows, t0 = 0, table types), all columns
    keys: rizzdb_lsm::KeyLogWriter,       // (encoded key, ts, Option<seq>)
    first_ts: Option<Timestamp>,         // oldest entry (age rule)
}
#[derive(Clone)]
pub(crate) struct MemRoot { rows: DeltaRoot, keys: KeyLogRoot, bytes: usize, first_ts: Option<Timestamp> }
pub(crate) struct Frozen { mem: MemRoot, freeze_ts: Timestamp, next_sequence: u64, live_bytes: u64, token: u64 }
/// What a reader loads (one root cell clone per call or chunk).
pub(crate) struct LsmRoot {
    mem: MemRoot,
    frozen: Arc<[Arc<Frozen>]>,          // newest first; at most `max_frozen` (2) per table
    version: Arc<rizzdb_lsm::Version>,    // rows and keys levels of `Arc<RunHandle>`
}
pub(crate) struct LsmShared {
    root: RootCell<LsmRoot>,             // LockClass::Lsm, O(1) holds
    applied: AtomicU64, lower: AtomicU64,
    install: Mutex<()>,                  // LockClass::Lsm; serializes root publications
    flush: Mutex<()>,                    // one flush of this table at a time; no commit waits on it
    writer: Mutex<MemWriter>,            // LockClass::Authority; taken only in the commit section
    retained: Mutex<RetainedLog>,        // below
    stats: LsmStats,
}
```

- **The row memtable is the Phase 11 delta log** (`DeltaWriter`/`DeltaRoot`): typed column chunks
  of atomics, an overflow dictionary arena for text and an arena for JSON, a `RowId` index of
  sorted runs plus a tail of at most N entries sealed by the writer, tiered run merges installed
  in O(runs). The memtable segment is empty, so every text value is an overflow code (stored once
  per memtable). Additions in `rizzdb-column` (`view.rs`), each a read of the published root:
  - `newest_at(seq, ts) -> Option<(Timestamp, Option<u32>)>`: the newest entry of `seq` with
    `ts ≤ T`: `None` = no entry, `Some((t, None))` = tombstone, `Some((t, Some(e)))` = entry `e`
    (the tri-state an LSM needs: a tombstone stops the search in older sources);
  - `values(entry) -> Vec<Value>` (all columns; a `Row` is built from it);
  - `versions_of(seq) -> Vec<(Timestamp, Option<u32>)>` newest first (`retained_values`);
  - `cursor(after: Option<u64>) -> DeltaCursor`: entries in `(seq asc, ts desc)` order from
    after `after` (a k-way merge of the runs and the sorted copy of the tail, as `merge_scan`
    reads them);
  - `heap_bytes() -> usize` (chunks, arenas, runs, tail; counted against the write buffer).
- **The key memtable** (`KeyLogWriter`/`KeyLogRoot`, `rizzdb-lsm::keylog`) applies the same
  discipline to byte keys: set-once chunks of `(Arc<[u8]>, ts, owner: u64 | TOMBSTONE)` (the
  `SetOnce` and `Arena` types of `rizzdb-column` made public), runs sorted by `(key, ts desc)` and
  sealed by the writer at N entries, tiered merges with the same `RunMergePolicy`, readers that
  read only below the published length. Reads: `newest_at(key, ts)`, `cursor(from: Bound<&[u8]>)`.
- **Apply** (commit section, inside the authority apply of Phase 11's step 2, under
  `PoisonOnUnwind`): lock `writer`; for each `Applied`: append the row entry (`append(row, ts,
  Some(values))` or a tombstone); an insert appends `(key, ts, seq)`, a delete `(key, ts,
  TOMBSTONE)` with `prev.key`; record retained and live bytes; then, if the memtable reached
  `memtable_bytes`, **freeze** (below); then publish: lock `install`, `root.swap(LsmRoot { mem:
  writer's new roots, frozen: current.frozen, version: current.version })` (O(1): Arc clones),
  unlock; then `applied.store(ts, Release)` (Phase 11 writer order: data → root → `applied` →
  `visible_ts`). A commit that does not touch the table stores `applied` only. Work in the
  section: O(mutations) appends and one seal of ≤ N entries at most per N appends (Phase 11).
- **Apply cannot fail** on valid input (ADR-0013); a panic poisons the engine (ADR-0016: the
  memtable is part of the authority).
- **Freeze** (commit section only: in apply, or in a commit-section step of the storage task or
  of a checkpoint capture): replace `rows` and `keys` by empty writers; `Frozen { mem: final
  roots, freeze_ts: F, next_sequence: durable meta's value at F, live_bytes: at F, token }` where
  `F` is the authority's `applied_through` (every commit `≤ F` of this table is in this or an
  older memtable); publish `LsmRoot { mem: empty, frozen: [new] ++ current.frozen, version }`
  under `install`. O(frozen). **`max_frozen` (2) is a soft limit** enforced by the write stall
  before the commit section; freezes by the age and budget rules, by checkpoints and during replay
  can exceed it (review 13b-8). The frozen list is therefore bounded by `max_frozen + 2` in normal
  operation (one checkpoint freeze plus one rule freeze while committers are stalled), asserted
  ≤ N, and a freeze copies at most that many `Arc`s. One large transaction lands in one memtable
  (it may exceed `memtable_bytes`; the freeze follows its apply), bounded by the 16 MiB record limit.
- **Memtable run merges** (the delta log's and key log's tiered merges) are computed by the
  storage task outside every lock and installed by a commit-section step with maintenance
  priority (Phase 11's run-merge install: O(runs)), then the root is published as in apply.

### Run file (`<id>.run`)

All integers little-endian. A run holds entries of one tree of one table, sorted as above.

| Region | Layout |
| --- | --- |
| Header (24 bytes) | 13a envelope (`NXRUN\0\0\x01`, `file_id: u64`) \| `tree: u8` (1 row, 2 key) \| 3 bytes 0 \| `table: u32` |
| Data blocks | consecutive; target size `block_bytes` (4 KiB) of encoded entries; a block holds at least one entry (a larger entry forms its own block); all versions of a key may span blocks |
| Index block | `count: u32` (= blocks) \| `count × u32` entry offsets (relative to the block) \| per block: `last_key: u32 len + bytes` \| `last_ts: u64` \| `offset: u64` \| `len: u32` (block length including its trailer). Kept in memory as the raw bytes and binary-searched in place through the offset array (no per-entry allocation), so the pinned metadata is the bytes on disk (review 13b-2.9) |
| Filter block | `k: u8` \| `bits: u64` (a multiple of 64, ≥ 64) \| `bits / 64` words `u64` |
| Properties block | `entries: u64` \| `distinct_keys: u64` \| `tombstones: u64` \| `shadowed: u64` (entries with a newer entry of the same key in this run) \| `max_shadow_ts: u64` (largest `ts` of an entry that shadows one) \| `min_ts: u64` \| `max_ts: u64` \| `min_key`, `max_key` (u32 len + bytes) \| `data_bytes: u64` (sum of encoded values) \| `schema_columns: u32` (column slots of the `TableDef` the rows were encoded with, ADR-0020's schema version) \| `origin: u8` (1 flush, 2 compaction, 3 replay spill) |
| Footer (64 bytes, at `len − 64`) | below |

Entry encoding inside a data block (no `value_len` and value for a tombstone):

```text
key_len: u32 | key | ts: u64 | kind: u8 (0 tombstone, 1 put) | value_len: u32 | value
```

Block trailer: `entry_count: u32 | crc: u32`, with `crc = crc32c(block bytes before the crc)`.

| Footer offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | `index_offset` |
| 8 | 4 | `index_len` |
| 12 | 8 | `filter_offset` |
| 20 | 4 | `filter_len` |
| 28 | 8 | `props_offset` |
| 36 | 4 | `props_len` |
| 40 | 4 | `meta_crc` = crc32c(index ‖ filter ‖ props bytes, contiguous in the file) |
| 44 | 4 | `block_count` |
| 48 | 8 | `file_id` (again) |
| 56 | 4 | magic `NXRF` |
| 60 | 4 | `footer_crc` = crc32c(footer bytes 0..60); the manifest's `FileRef::footer_crc` |

- **Opening** (`RunHandle::open(vfs, &RunRef, cache)`): `FileRef` checks of 13a (present, `len`,
  `footer_crc`), header magic, id, tree and table; read the meta region with one `read_at`,
  check `meta_crc`; decode index, filter, properties; cross-check the `RunRef` (`entries`,
  `data_bytes`, `min/max_ts`, `min/max_key`) against the properties. The index, filter and
  properties stay in the handle (pinned; counted as run metadata). Any failure:
  `StorageCorrupted { file, offset, reason }`.
- **Reading a block:** cache lookup by `(file_id, offset)`; a miss reads `len` bytes with one
  `read_at`, checks the trailer CRC and decodes (rows decoded to `Row` once), inserts into the
  cache. A CRC or decode failure: `StorageCorrupted` with the block's offset.
- **Bloom filter** over the run's distinct keys: `bits = max(64, round_up_64(distinct_keys ×
  bits_per_key))` (default 10 bits per key), `k = clamp(round(bits_per_key × ln 2), 1, 30)` (7);
  `h = xxh64(key, seed 0)`, `h1 = h as u32`, `h2 = (h >> 32) as u32 | 1`; probe `i` sets bit
  `(h1 + i × h2) mod bits` (wrapping u64 arithmetic). Expected false-positive rate about 0.8 %
  (measured, exit criterion 9). A point lookup skips the run if a probe bit is 0.
- **Writer** (`RunWriter`): `new(vfs, id, tree, table, schema_columns)`, `push(key, ts, value)`
  in sorted order (debug-asserted), `finish() -> RunRef`: appends blocks as they fill (memory:
  one block, the index entries, the filter's key hashes as `u64`s — 8 B per distinct key — and
  the properties), then index, filter, properties, footer, `sync()`. The caller syncs the
  directory before the manifest install.

### The table's manifest entry (13a kind 3)

`replay_from` = the `freeze_ts` of the newest flushed memtable (or a checkpoint's `C` raised by
`RaiseReplayFrom`), so the WAL after it holds exactly what the memtables held; `next_sequence`
and `live_bytes` = the authority's values at `replay_from`; `rows` and `keys` = the levels.
Level 0 lists runs newest first (flush order); levels ≥ 1 hold non-overlapping runs sorted by
key. The `RunRef` fields repeat the run's properties so a manifest can be checked and compactions
planned without opening files.

### Read paths

**Source order invariant.** For every key, every entry in a newer source has a larger `commit_ts`
than every entry of that key in an older source, where the order is: active memtable → frozen
memtables (newest first) → L0 runs (newest first) → L1 → … → L6. Flushes preserve it (freezes
happen in commit order, flushes oldest first, each to the front of L0); compactions preserve it
(an L0 compaction takes every L0 run; an `Li → Li+1` compaction moves all entries of its key range
in `Li` together with the overlapping `Li+1` runs; outputs split only between keys); trivial moves
preserve it (only a sole L0 run, or an `Li` run with no `Li+1` overlap). Asserted in debug builds
at every install (L0 `max_ts` order, level key ranges) and by the proptest.

Hence the **point read** at `T` of key `k`: probe sources in order; in each, the newest entry of
`k` with `ts ≤ T` (memtable: `newest_at`; levels ≥ 1: the one run whose key range contains `k`;
runs: Bloom, index binary search, block, binary search); the first source that has one decides:
a put is the answer, a tombstone means absent.

```rust
impl Authority for LsmAuthority {
    fn get(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>>;               // row tree point read
    fn key_owner(&self, ts: Timestamp, key: &Value) -> Result<Option<RowId>>;    // key tree point read
    fn get_by_key(&self, ts: Timestamp, key: &Value) -> Result<Option<(RowId, Row)>>; // key_owner, then get
    fn scan_chunk(&self, ts: Timestamp, after: Option<RowId>, max: usize) -> Result<RowChunk>;
    fn scan_key_range(&self, ts: Timestamp, range: &KeyRange) -> Result<Vec<(RowId, Row)>>;
    fn retained_values(&self, horizon: Timestamp, column: ColumnId, rows: &[RowId], max: usize)
        -> Result<RetainedBatch>;
    // …
}
```

- `get_by_key`: **one root load for both trees** (review 13b-6); the key tree gives `seq`
  visible at `T`; the row tree read in the same root at `T` must find a put (both trees receive
  every commit in the same apply and are published in one root). A miss can happen legitimately
  only if the reader's pin was excluded and a compaction dropped versions below `T`. **After** the
  miss, the authority loads `version_horizon` (Acquire; review 13b-2.7: loaded before the read it
  could predate the compaction's drop): if `T ≥` it, the miss is corruption (`StorageCorrupted` naming the table and
  key; debug assertion); else the authority returns `Err(SnapshotTooOld { requested: T, horizon })`,
  which the read guard's leave check confirms (the pin is excluded) and reports as usual.
- `scan_chunk(ts, after, max)`: one root load; a merging iterator over every source positioned
  after `after`, in `(key, ts desc)` order; per key, the first entry with `ts ≤ T` decides (by the
  invariant it is the newest across sources); visits at most `max` keys (live or not), returns
  the visible puts, `resume_after` = the last key visited, `None` at the end. Work: keys visited.
  Consistency across chunks is Phase 10's argument (the reader's pin keeps `T ≥` the version
  horizon; nothing at or below `T` that is visible is ever dropped; each chunk may load a newer
  root).
- `scan_key_range(ts, range)`: the key tree's merging iterator over `[encode(start), encode(end)]`,
  newest `≤ T` per key, puts only, then one row-tree point read per key (ADR-0014: primary-key
  ranges are a key-tree scan plus a lookup per row); chunked by the authority's batch for memory.
- `retained_values(horizon, column, rows, max)`: loads `applied` (Acquire) **before** the root
  (review 13b-7: the returned `applied_through` must be covered by the root the values come from;
  loom model 6); per row, `versions_of` across sources (the
  version visible at `horizon` and every newer one), the column's distinct values, `settled`;
  work = versions walked (Phase 10 rule, prefix within `max`, a chain longer than `WORK_BOUND`
  not walked).
- **No lock is held while reading** except the root cell for one clone and a cache shard for a
  lookup; reads run outside the commit section (asserted, Phase 10) and do I/O.

### Block cache

`rizzdb_lsm::BlockCache`: 16 shards, each a `Mutex<Shard>` with `HashMap<(FileId, u64), (Arc<Block>,
u64 tick)>` and a `BTreeMap<u64, (FileId, u64)>` for LRU order; capacity in bytes (`charge` =
the decoded block's heap bytes, computed by `Block::decode` from the real sizes, measured against
real allocations in a unit test within ±50 %), split evenly across shards. `get` and `insert` hold a shard for
O(log n); eviction drops the cache's `Arc` (a reader holding the block keeps it). Only data blocks
are cached; index, filter and properties are pinned in their `RunHandle`. A file's blocks are
evicted when its handle drops (`evict_file`, O(blocks of the file) spread over shard holds of at
most N entries). The commit section never takes a shard lock (it does not read), so the cache is
outside ADR-0019's invariant; it reports hits, misses, evictions and bytes.

### Flush (the table component's checkpoint; ADR-0014: "a memtable flush is a checkpoint")

Storage task (or a checkpoint, or replay), outside the commit section, holding the table's
`flush` mutex:

0. **Entry-less tables flush without an install** (review 13b-1, 13b-3.1): a table created after
   the manifest's `checkpoint_ts` has no entry to edit. Its flushes run steps 1–3 as usual, but
   step 4 is replaced by an **in-memory install only**, like a replay spill: the runs join the
   `Version` (under `install`, O(1) swap) and the frozen memtable leaves the root, with no manifest
   write. **The in-memory install takes the manifest mutex** (lock order `flush` → manifest →
   `install`, as step 4; review 13b item 1/spec, finding 2): under it the flush decides "the table
   has an entry → step 4 (`AddL0Runs`), else in-memory", appends its outputs to
   `LsmShared::uninstalled`, builds the new `Version` (O(runs)) and swaps the root under `install`
   (O(1)). So an in-memory install never interleaves with `installed` (below), which runs under the
   same mutex: neither can publish a `Version` built from an `uninstalled` list the other changed,
   and no run is decided in memory after the creating entry was installed. WAL retention is unaffected (no `replay_from` is raised, and the table has none: the WAL
   from its `created_at` stays until a checkpoint names it). The uninstalled runs are orphans at
   recovery, and the WAL replays their data. The next `checkpoint()` at a `C ≥ created_at`
   creates the entry with `Replace(LsmEntry)` naming the uninstalled runs with `freeze_ts ≤ C`
   (oldest first, plus the flushes of its own capture); **`AddL0Runs` never creates an entry**
   (resolution of the 13a open item, below). Runs flushed in memory with `freeze_ts > C` stay
   uninstalled and are named by the table's next install (step 4).
   Memory stays bounded as for any table; no checkpoint ever runs inside `commit()`; the storage
   task requests a checkpoint when an entry-less table has `l0_trigger` uninstalled runs (that
   checkpoint is started holding no LSM lock: edge checkpoint-run → `flush`, review 13b-2.3).
   Compactions of a table wait until it has an entry and no uninstalled runs.
1. Take the oldest `Frozen` `f` of the current root (flushes run oldest first). The **in-progress
   flush** is shared state (`LsmShared::flush_state`, behind the `flush` mutex; review 13b-10):
   the stepped writer of `f`, its outputs and `f.token`. Whoever holds the `flush` mutex — the
   storage task, a checkpoint's `write_checkpoint`, a stalled committer's help — continues it
   from where it stopped and may drive it to completion; nobody restarts it.
2. `H = min(version_horizon, f.freeze_ts)` (the engine's published version horizon, Acquire).
3. Write at most two runs (rows, keys; a tree with no entries in `f` writes none) from
   `f.mem`'s cursors in `(key, ts desc)` order, applying the **memtable drop rule**: for each key,
   keep every entry with `ts > H` and the newest entry with `ts ≤ H`; drop older ones. Tombstones
   are kept (older entries of the key may be in runs). Steps of at most one block (≤ 1 024 entries
   and ≤ `block_bytes`); between steps the task yields. **Ids are allocated by the flush itself**
   (the checkpointer's allocation under the manifest mutex, recorded in `flush_state`, not in any
   checkpoint's `ComponentFiles::created`; review 13b item 1/spec, finding 3): the flush owns its
   outputs until an install (durable in step 4, or in memory in step 0) hands them to the `Version`,
   and only the flush's own error path (step 5) retires them. A checkpoint's `write_checkpoint`
   that drives a flush therefore never records its run ids, and a failed checkpoint never retires
   a run that a flush installed (13a's "retire the files this attempt created" stays exact: it
   covers the system file and full-state files only). `sync()` each run, `sync_dir`.
4. **Install** (manifest mutex): check that `f.token` is still the oldest frozen memtable of the
   current root (else an engine bug: debug assertion, release: retire the outputs and restart);
   `next = current` with 13a's edit `AddL0Runs { rows, keys, ts: f.freeze_ts, next_sequence:
   f.next_sequence, live_bytes: f.live_bytes }` applied to this table's (existing) entry, where
   `rows` and `keys` are the table's **uninstalled runs** (`LsmShared::uninstalled`, oldest first:
   in-memory flushes of step 0 that a creating checkpoint could not name because their `freeze_ts`
   was above its `C`) followed by `f`'s outputs (the runs go to the
   front of L0: they are newer than every L0 run already listed and older than any L0 run added
   later, because flushes and spill installs run oldest first; `replay_from = max(replay_from,
   ts)`); `install(next)`; then, still under the manifest
   mutex, publish **through `installed`** (below; the same routine, with `f` to remove): build the
   new `Version` from the installed entry plus the runs still in `uninstalled` (O(runs), outside
   `install`), drop the runs the entry names from `uninstalled`; lock `install`; publish `LsmRoot {
   mem: current.mem, frozen: current.frozen − f, version: new }` (O(frozen) `Arc` clones); move
   the swapped-out root into a local retired list; unlock; drop the retired root (and with it
   possibly the last reference to `f`'s memory) after `install` is released (review 13b-9);
   advance and notify `storage_progress` (stalled committers). `installed` is the **only** place
   runs leave `uninstalled` (step 4, a checkpoint's install, compaction installs alike).
5. On an error in 3 or 4 (before the install is durable): the flush retires its own outputs; `f`
   stays frozen; the attempt is counted and retried with backoff (`rebuild_backoff` doubling,
   clock seam).

| Crash point | Recovery |
| --- | --- |
| during 3, or after 3 before the install is durable | outputs are orphans (deleted by recovery's cleanup); the entry's old `replay_from` makes replay refill the memtable |
| install torn | as above, plus 13a's torn-newer-manifest rule |
| install durable, root not yet published | recovery uses the new entry; replay starts after `f.freeze_ts` |

### Leveled compaction in bounded steps

Per tree, independently. Configuration (`LsmConfig`): `l0_trigger = 4`, `l0_stop = 12`,
`level_base_bytes = 32 MiB` (target of L1), `level_ratio = 10`, `levels = 7`, `run_target_bytes
= 8 MiB`.

- **Score** (computed from the in-memory `Version`): L0: `runs / l0_trigger`; `Li` (1 ≤ i < 6):
  `bytes(Li) / (level_base_bytes × 10^(i−1))`. The highest score ≥ 1 is compacted (ties: lower
  level).
- **Inputs:** L0: every L0 run plus the L1 runs overlapping their union's key range. `Li`: the
  first run after the level's round-robin cursor (by `min_key`, wrapping; in memory) plus the
  overlapping `Li+1` runs. Output level `i + 1`.
- **Trivial move:** input runs with no overlap in the output level, pairwise key-disjoint
  (several L0 runs, e.g. insert-only flushes of increasing keys) and with `shadowed = 0` and
  `tombstones = 0` move by a manifest edit only (no rewrite). A push-down (below) without
  overlap in the next level moves trivially even with garbage: the drops are deferred to the
  base level.
- **GC compaction** (when no score ≥ 1): candidates count only what a rewrite would actually
  drop (review 13b-4): shadowed entries (`max_shadow_ts ≤ H`), plus tombstones `≤ H` **only if
  the run is at its base level** for its whole key range (no run in a deeper level overlaps it;
  decided at pick time). A run with `droppable ≥ entries / 4` is rewritten into the same level.
  A run whose tombstones are not at their base level and whose `max_ts ≤ H` (review 13b-2.9: a
  push-down cannot drop anything newer than `H`, so pushing younger runs gains nothing) is instead
  **pushed down** (a normal
  compaction of that run into the next level) when its `tombstones ≥ entries / 4`, until it
  reaches a level where they are droppable or the bottom. Each GC compaction strictly decreases
  the droppable count it was picked for, and a push-down strictly increases the run's level, so
  GC picking terminates without new writes (termination proptest). **Amended by work item 9**
  (rule B): no push-down of level 0 while the tree has write traffic (entries of that tree in
  the active or a frozen memtable; per tree since the review of item 9, M1), unless it is a
  trivial move; the level-0 score takes such runs down.
- **Merge** of the inputs in `(key, ts desc)` order with the **compaction drop rule** (ADR-0014;
  LevelDB's against `smallest_snapshot`), `H` = the version horizon read once at compaction
  start (monotonic, so every snapshot that can still read is at or above it; no pin is needed:
  the inputs are immutable files): for each key keep every entry with `ts > H` and the newest
  entry with `ts ≤ H`, unless that one is a tombstone and the key is at its **base level** (no run
  in a level below the output level has `min_key ≤ k ≤ max_key`), in which case it is dropped too;
  drop every older entry. Inputs in levels above the output level and memtables hold only newer
  entries (source order invariant), so they need no check.
- **Outputs** are split when the current output reaches `run_target_bytes`, only between two
  keys. Each step reads at most 1 024 input entries **and** writes at most one output block
  (review 13b-16: dropped entries count, so a step over garbage is bounded too); the compaction's state
  (input cursors, current writer, outputs so far) is **per tree**, behind a mutex
  (`LsmShared::compaction[tree]`, like `flush_state`; review 13b-2.5): at most one compaction per
  tree runs at a time, and whoever holds the mutex continues it; a `cancel` flag (engine drop, a
  stale base detected early) is checked per step. Lock order: compaction mutex → manifest mutex
  (install); never together with the `flush` mutex.
- **Install** (manifest mutex): if every input run is still in the current entry (by `FileId`),
  `next` = the entry with the inputs removed and the outputs inserted in the output level (key
  order); `install(next)`; then build the new `Version` under the manifest mutex (O(runs), at
  most N runs asserted) and swap it in under `install` (O(1); the swapped-out root dropped after
  `install` is released, review 13b-9). Else (stale: a concurrent compaction of the
  other tree never touches this tree; staleness arises only from an engine drop or a bug) retire
  the outputs. The inputs leave the `Version`; their handles drop when the last root that holds
  them is dropped (below).

| Crash point | Recovery |
| --- | --- |
| during the merge, or before the install is durable | inputs still referenced; outputs orphans |
| install durable, root not published | the new entry; inputs unreferenced, deleted by recovery's cleanup |
| after publication, before the inputs are deleted | inputs unreferenced (< `next_file_id`), deleted by recovery's cleanup or the next runtime cleanup |

### Run file lifecycle

`RunHandle` holds an open `Box<dyn VfsReadFile>` (new `Vfs::open_read`: a shared, read-only
handle, `Send + Sync`, `len` and `read_at`; both implementations, contract test) and a clone of
the checkpointer's `RetireQueue`. Its `Drop` pushes its `FileId` to the queue and evicts its blocks.
A run is deleted only by `Checkpointer::cleanup`, which deletes a retired id only if the current
manifest does not reference it. Hence a run file is never removed while a reader holds a root that
names it, and never while a durable manifest names it (loom model 4). Readers on an old root keep
working on both `Vfs` implementations without depending on unlink semantics.

### `LsmAuthority`: coverage, GC, retained and live bytes

- **Coverage** `[lower, applied]`; `lower` is raised by `prune` and never above the version
  horizon (ADR-0013). During replay `[replay_from, applied]`; after `end_replay`, `[visible,
  visible]`.
- **`prune(horizon, max)`**: `lower = max(lower, horizon)`; pops at most `max` entries of the
  retained log with `ts ≤ horizon`; `more` if some remain. Physical reclamation happens in
  flushes and compactions, which read the horizon GC publishes (`EngineInner::version_horizon`,
  Phase 11) — GC never waits for them.
- **Read guard** (Phase 10): a flush or compaction drops versions below `H`, where `H` was read
  (Acquire) from `version_horizon`, which GC stored (Release) after `horizons()` excluded every
  pin below it (Release before the horizon returns); the drop reaches a reader only through the
  root cell's mutex. So a reader that observed a root without those versions observes its pin's
  exclusion in its leave check (loom model 3).
- **Retained bytes** (ADR-0017 amendment 3, the Phase 10 definition applied to this component):
  `Σ prev.len` over the updates and deletes committed in `(Hv, Hc]`. The superseded length comes
  from `Applied::prev` (13a), not from reading the old version in the commit section. Stored in a
  **prefix log** (`RetainedLog { entries: VecDeque<(Timestamp, u64 cum)>, popped_cum }`): an
  update at `t` adds to the last entry if it has timestamp `t` (one commit), else pushes `(t,
  last_cum + len)` — O(1) in the commit section. When the log exceeds `RETAINED_CAP` (65 536)
  entries, GC's `prune` step **coarsens** it outside the commit section (review 13b-13): it merges
  adjacent pairs of the oldest entries (keeping the later timestamp and its `cum`), at most N
  merges per hold, until the log is at most `RETAINED_CAP / 2`. `cum_at(x)` = cum of the last entry
  with `ts ≤ x` (binary search), else `popped_cum`. Exact until the first coarsening (always in the
  equivalence proptest); afterwards the error is at most one merged entry's bytes per horizon (an
  undercount). Memory ≤ 2 MiB per table. Unit test with a cap of 8. After recovery the log is empty (both horizons equal `visible_ts`). The log's mutex is
  taken by the commit section (one push) and by GC (`prune`: at most `max` pops;
  `retained_bytes`: two binary searches), so it is an ADR-0019 subject, timed as `Authority`, with
  at most N items per hold.
- **Live bytes**: `+= row_len(new) − prev.len` per put (inserts `prev = None`: `− 0`), `−= prev.len`
  per delete; persisted in the manifest entry at `replay_from`; replay adjusts it with the `prev`
  of its validation reads.
- **Counters**: `version_count` = entries in memtables and runs (physical, including garbage);
  `key_count` = key-tree entries. Tests that assert GC effects on these counters pin
  `RowStorage::Reference`.
- `supports_updates` is true; `allocate_sequence` is an atomic counter starting at the
  component's `next_sequence` (raised by replay).

### Durability methods (13a's trait)

- `component()`: the last installed LSM entry (kept by `installed`), `None` for a table created
  after the current manifest (13a); `needs_write()` is true exactly then (13b-1).
- `begin_checkpoint(C, next_sequence)` (commit section, O(1) plus a freeze's O(frozen)): if the
  active memtable is non-empty, freeze it at `C` (`= applied`); records the live bytes at `C`
  under the ticket's `token`; **`dirty = needs_write() || !frozen.is_empty() ||
  !uninstalled.is_empty()`** (review 13b item 1/spec, finding 1). So an entry-less table is
  always dirty (`needs_write`), also when it is empty (its `Replace` has empty levels), and a table
  whose only pending state is uninstalled runs is dirty too. The capture reads "uninstalled runs
  exist" from the published root (its `Version` marks the uninstalled runs; root cell, a leaf), not
  from `LsmShared::uninstalled`, which changes only under the manifest mutex the commit section
  never takes. Exact enough: on a table with an entry the list only shrinks (installs name its
  runs), and the creating checkpoint's `installed` published it before the checkpoint-run mutex
  let the next capture start; a stale "non-empty" only makes `write_checkpoint` find nothing left
  to name and return `RaiseReplayFrom`. **Amended by work item 9** ("Write amplification with
  checkpoints", rule A): the active memtable is frozen only for an entry-less table, before the
  storage starts, with uninstalled runs, or at `checkpoint_wal_bytes / 2` of WAL held back
  (measured from where the table's `replay_from` stands); otherwise a non-empty memtable stays
  active, the ticket keeps the WAL (`keeps_wal`), is carried forward unchanged when clean, and
  `write_checkpoint` returns the no-op `RaiseReplayFrom { ts: 0, next_sequence: 0 }` after its
  frozen flushes instead of raising the entry to `C`.
- `write_checkpoint(ticket, ..)` (under the `flush` mutex):
  - **Table with an entry, frozen memtables `≤ C`:** flush each, oldest first, with its own
    install (step 4, as the storage task's; its `AddL0Runs` names the uninstalled runs first);
    returns `RaiseReplayFrom { ts: C, next_sequence }`. Freezes after the capture have `freeze_ts >
    C` and stay frozen. The checkpoint's single install then raises the entry to `C` (13a step 5).
  - **Table with an entry, uninstalled runs, nothing frozen `≤ C`:** returns `AddL0Runs { rows,
    keys: the uninstalled runs with freeze_ts ≤ C (oldest first), ts: C, next_sequence, live_bytes:
    the value recorded at C }`. Without it the table would be carried forward as clean, its
    `replay_from` raised past the runs' data while no manifest names them: after the WAL is
    truncated a crash loses them (the scenario below). Between this `write_checkpoint` and the
    checkpoint's install a flush of the same table may install and name the same runs, so 13a's
    `AddL0Runs` apply (item 5) **skips runs the current entry already names** (by `FileId`) and
    sets `live_bytes` and `next_sequence` only if `ts ≥` the current entry's `replay_from` (a
    newer flush install already moved them). Uninstalled runs exist on a table with an entry
    only after a creating `Replace` that could not name them (step 0) or a re-persist's spill
    list; their `freeze_ts ≤ C` holds for every capture after the in-memory install, because a
    flushed memtable was frozen before it.
  - **Clean tickets** (no entry missing, nothing frozen, nothing uninstalled) are not called: they
    are carried with `RaiseReplayFrom` as in 13a.
  - **Table without an entry** (created after the current manifest): no durable flush installs.
    Its frozen memtables `≤ C` are flushed as step 0 flushes (in-memory installs under the
    manifest mutex, so their runs join `uninstalled` and the `Version` at once); then it returns
    `Replace(TableComponent::Lsm(LsmEntry { replay_from: C, next_sequence, live_bytes at C, rows,
    keys }))` naming every uninstalled run with `freeze_ts ≤ C` (L0 only, newest first), which the
    checkpoint's install applies to the missing entry (review 13b-1, 13b-2.1, 13b-3.1; the 13a
    open item's resolution). `C ≥ created_at` holds because the capture's header at `C` lists the
    table. **If the checkpoint fails** (this table's write or a later table's, or the install),
    nothing is retired: the runs were installed in memory, are read through the `Version`, stay in
    `uninstalled`, and the next checkpoint's `Replace` names them; a crash before that leaves them
    orphans whose data the WAL from `created_at` replays (finding 3). A flush interrupted by an
    error inside `write_checkpoint` retires its own outputs (step 5) and `f` stays frozen.
- **`installed(entry)`** (manifest mutex held, after the manifest is durable; review 13b-2.4) is
  the only place an installed edit becomes visible in memory and the only place runs leave
  `uninstalled`: it drops the runs the entry names from `uninstalled`, builds the new `Version` from
  the entry plus the runs still uninstalled (in front of L0: they are newer than every named run)
  (O(runs), outside `install`), removes the frozen memtable of a step-4 flush if one is given, then
  swaps the root under `install` in O(1) and drops the swapped-out root after releasing it. Step 4,
  the checkpoint's install and compaction installs all publish through it. Because step 0's
  in-memory installs take the same manifest mutex, no run appended to `uninstalled` between its
  `Version` build and its swap can be lost from the root (finding 2). 13a's "O(1)" for `installed`
  is restated accordingly (O(runs) under the manifest mutex, O(1) under `install`).
- **The lost-run scenario** (finding 1; acceptance of items 5 and 6): an entry-less table T;
  checkpoint capture at C (T dirty by `needs_write`); between capture and install, T's storage
  task freezes and flushes R2 in memory (`f2 > C`, so `uninstalled = [R2]`); the install applies
  `Replace` at C, which cannot name R2; a later checkpoint at `C2 > f2` with T otherwise clean
  (active memtable empty, nothing frozen) must be dirty and return `AddL0Runs { [R2], ts: C2 }`;
  the WAL is then truncated below C2, the engine crashes, and recovery must read R2's rows from the
  manifest. Before this fix T was clean at C2, `RaiseReplayFrom(C2)` dropped the WAL that held R2's
  data, and R2 was an orphan.
- **Open** (`new_authority` at recovery): an LSM entry → `RunHandle::open` for every run, a
  `Version` from the levels (invariant checked), empty memtables, `applied = lower = replay_from`,
  `next_sequence` and `live_bytes` from the entry.
- **Replay** (13a's `ReplayTarget`): validation reads (`get`/`key_owner` at `ts − 1`) return the
  `prev` used by apply; apply as in the commit section; a memtable that reaches `memtable_bytes`
  during replay is frozen and **spilled**: written to L0 runs that are **not installed** during
  replay (review 13b-2). The runs join the in-memory `Version` (so validation reads see them) and
  are installed by recovery's re-persist checkpoint: `write_checkpoint` returns `AddL0Runs` for
  the spilled runs (oldest first, then the final memtable's flush) with `ts = visible_ts`, so the
  re-persist names every spilled run (review 13b-2.1); a table created in the replayed tail has no
  entry, so its spills and final flush are returned as the creating `Replace(LsmEntry)` at
  `visible_ts` instead. Their ids come from 13a's pre-replay lease
  extension, which is sized for them. No
  manifest is written mid-replay, so a `StopBefore` truncation and a crash during replay both leave
  the pre-recovery manifest in force; spilled runs are orphans until the re-persist. Memory stays
  bounded (one memtable plus the frozen being written).
- **Mixed databases:** full-state tables (existing ones) and LSM tables (new ones) coexist in
  one manifest and one engine; each table's authority follows its component kind, so a database
  opened with `RowStorage::Lsm` keeps its full-state tables on the reference authority.
- **Storage kind in the catalog** (review 13b-3.3): from 13b on, `CatalogChange::CreateTable`
  records the table's storage kind (`TableStorage { Reference, Lsm }`, chosen from
  `EngineConfig::row_storage` at creation) with `kind_version` 2 of the catalog record (Phase 9's
  scheme; `rizzdb-log` codec). A `CreateTable` with `kind_version` 1 (P0 and 13a WALs and system
  files) means the reference authority. Replay of a `CreateTable` creates the authority its record
  names, whatever the current configuration, so a table created in a replayed WAL tail keeps its
  kind. The system file stores the records as written, so the kind survives checkpoints. No
  conversion in Phase 13 (deferred, see Scope).
- `RowStorage::Reference` with an LSM entry at open → `Error::Unsupported { message: "table
  <name> is stored as an LSM tree" }`.

### Fallible reads and errors

Authority read methods return `Result` (13b item 1; the reference and columnar test authorities
never fail): `get`, `get_by_key`, `key_owner`, `scan_chunk`, `scan` (provided), `scan_key_range`,
`retained_values`, `latest` (provided). Callers propagate: `Txn` reads return the error after the
read guard's leave check (an excluded pin still reports `SnapshotTooOld` first); representation
builds count an error as a failed attempt (Phase 11 backoff); an index prune pass ends at an error
(retried next pass); the checkpoint source returns it (the checkpoint fails, nothing installed).
A read error never poisons the engine. New `rizzdb_core::Error` variants:

- `StorageCorrupted { file: String, offset: u64, reason: String }`: a run block or meta region
  that fails its CRC or decode, or a key-tree entry without its row. Permanent: the same read fails
  again; a compaction that meets it stops for that tree (`LsmStats::corrupt_trees`) so it never
  rewrites around it.
- `WriteStalled { table: TableId, reason: String }`: a commit waited `stall_timeout` for a stall to
  clear (below). Nothing was written; `commit()` consumed the transaction, so a retry runs the
  work again in a new transaction (as after `WriteConflict`).

**`Txn::prepare` gains error paths** (review 13b-19): the stall wait (`WriteStalled`), the
corrupt-table check (`StorageCorrupted`, below) and a help step's I/O (`Io`). All run before the
commit mutex is taken and before anything is written: the database is unchanged, `commit()`
returns the error (its transaction is consumed), `Io` and `WriteStalled` are retryable with a new
transaction, nothing is poisoned (no `CommitOutcomeUnknown`). The liveness check runs before
the admission checks and again after them (they may wait), so an expired or excluded
transaction reports `SnapshotTooOld`, never an admission error.

**Corrupt trees** (review 13b-11): once a table's tree is in `corrupt_trees`, commits that write
that table fail fast in `prepare` with its `StorageCorrupted` (its memtables could never be
flushed into the corrupt tree), and its memtables are excluded from the global write-buffer rule,
so one corrupt table does not stall the others. Reads of other keys of the table still work.

### Storage tasks, stalls and the flushing rule

- **Storage work starts only after recovery's re-persist** (review 13b-3.2): the storage and
  checkpoint tasks are spawned, and `maintain_storage()` and help steps are allowed, only once the
  re-persist install (or the decision that none is needed) is done; until then only replay's own
  spills run. During replay **budget- and age-triggered freezes are disabled** (spills happen only
  at `memtable_bytes` per table), so 13a's lease formula and the 4× reopen bound hold (review
  13b-3.3).
- **One storage task per LSM table** (`TaskId::Storage(TableId)`, beside Phase 10's one task per
  representation, on the same executor; spawned at `create_table` and open) and one engine
  **checkpoint task** (`TaskId::Checkpoint`). Without an executor, `maintain()` runs one step of
  each and `EngineInner::maintain_storage()` runs steps until none has work.
- A **storage step** does the first that applies: (1) one step of the oldest frozen memtable's
  flush; (2) a memtable run merge (outside, then a maintenance-priority install); (3) the **age
  rule**: freeze (commit-section step) an active memtable whose `first_ts` entry was committed
  more than `max_memtable_age` (60 s, clock seam) ago; (4) one step of the current compaction, or
  pick one; else `Idle`. Steps are bounded by one block of work (≤ 1 024 entries), so tasks share
  the executor fairly (F4).
- **Checkpoint task:** runs `checkpoint()` when the WAL bytes appended since the last checkpoint
  capture exceed `checkpoint_wal_bytes` (64 MiB; `Durable::appended_bytes()`, a counter of encoded
  frames) — ADR-0018's "checkpoint frequency follows WAL volume". Caller-driven `checkpoint()`
  stays. Since work item 9 a checkpoint flushes an LSM memtable only past the WAL bound
  (`checkpoint_wal_bytes / 2` held back) or in the cases listed there; with the checkpoint task
  this bound keeps the WAL that memtables hold back below `1.5 × checkpoint_wal_bytes` plus a
  segment and the frames in flight (below, "WAL retention bound"), and `checkpoint_flushing()` flushes every memtable.
- **The flushing rule** (ADR-0017, deferred by Phase 10 to here): in-memory parts retained for old
  pins are flushed and released. For this authority, memtables never grow because of pins (they are
  bounded by `memtable_bytes` and flushed with every version a pin needs, which the pin then reads
  from runs), and the age rule flushes a memtable at most 60 s after its first entry, so no
  in-memory part outlives 60 s plus a flush, pins or not. Old roots are released when the reader's
  call returns (Phase 11: no `Txn` caches roots).
- **Write stall** (LevelDB's `MakeRoomForWrite`): before `Txn::commit` takes the commit mutex (as
  the maintenance-priority wait), a transaction that writes an LSM table waits while that table
  has `max_frozen` (2) frozen memtables, or `l0_stop` (12) L0 runs in either tree, or the total
  memtable bytes of all tables exceed `write_buffer_bytes`; it waits on `storage_progress`
  up to `stall_timeout` (60 s, clock seam), then fails with `WriteStalled`. The wait is a
  `Condvar` with a **generation counter** (`storage_progress: (Mutex<u64>, Condvar)`): the waiter
  reads the generation, re-checks the stall rule, and sleeps only while the generation is
  unchanged; every flush, compaction and freeze install increments it and notifies all (no lost
  wake-up; loom model 5; review 13b-12). Without an executor the committer **helps** (review
  13b-5, 13b-16, 13b-2.8): it runs `maintain_storage_for(table)` for the table the stall rule picked (the
  table it writes for the frozen and L0 rules, the largest memtable's table for the global rule),
  bounded per help call to completing one flush plus the compaction steps needed to bring that
  tree below `l0_stop`, then re-checks; the timeout still applies across help calls. Committers
  also help when the table's storage task panicked (the task is marked dead); a panicked
  checkpoint task is marked dead too, and the storage tasks then run the due checkpoints (agent
  code review of item 7); and a failed help
  step (a flush's I/O error) is waited out: the commit fails only with `WriteStalled` at the
  timeout (agent code review of item 6), and the committer helps again only once the failed
  job's backoff (`rebuild_backoff × 2^(k−1)`) has passed, sleeping on `storage_progress`
  meanwhile (agent code review of item 7). The help path
  is documented on `EngineConfig::executor`, and its tail (commit latency of helping committers)
  is reported separately in the measurements. **Cost of a help call:** at most one flush (one
  memtable, ≤ `memtable_bytes` of writes) plus the compaction steps of at most one L0 compaction
  (≤ `l0_stop × memtable_bytes` plus the overlapping L1 runs read and written). **A help call
  never waits for a checkpoint inside `commit()`:** a table without a manifest entry is helped like
  any other (its flush is an in-memory install, step 0), so it never stalls for lack of a
  checkpoint. **Amended (agent code review of item 6, ADR-0014 amendment 12):** once a help call
  leaves its table with `l0_stop` uninstalled runs, the helper runs a checkpoint naming them (it
  holds no lock), so without an executor the uninstalled runs and the WAL stay bounded; at most once
  per `l0_stop` flushes, a recorded deviation from round 3's rule, its tail reported in item 8.
  Such a help call then costs, on top of the flush, a **full engine checkpoint**: the capture,
  the flushes of every dirty LSM table's frozen memtables, and in a mixed database the full-state
  files of every dirty reference table. The helper only `try_lock`s the checkpoint-run mutex
  (agent code review of item 7): if a checkpoint is running (possibly on its own thread, when a
  checkpoint hook's commit helps) it skips the checkpoint and waits on `storage_progress`, and it
  re-checks the `l0_stop` rule under the mutex. **Waits observe the clock seam:** the condvar wait uses real-time slices
  of at most 10 ms and re-reads `EngineConfig::clock` after each, and `SimClock::advance` also
  notifies `storage_progress` through a registered hook, so `SimClock` tests time out
  deterministically. The budget rule makes the storage task freeze
  the largest active memtable (commit-section step) when the **active** memtables exceed
  `write_buffer_bytes / 2` (frozen bytes count for the stall only), and a candidate below a
  quarter memtable only while nothing is frozen (agent code review of item 6: counting frozen
  bytes made a slow flush freeze tiny memtables in a loop). The stall's total is checked first
  against an engine-wide memtable-bytes counter updated at every root publication (O(1)); only
  above the buffer are the tables scanned. The checkpoint task backs off after a failure
  (`rebuild_backoff × 2^(k−1)`). Stall time is counted (`LsmStats::stall_nanos`, histogram).

### Write amplification with checkpoints (work item 9)

Added after item 8 missed P1 exit criterion 5 (implementation note 6 of item 8). Decided by
agent judgment (delegated 2026-11-02): the fix belongs to this phase (a spec amendment with
its own review round, recorded in the Review log), not to Phase 17.

**Analysis** (item 8's L1 run: `SimVfs`, 1 M rows, about 1 000 commits/s, 20 % inserts, 10 %
deletes, random `RowId`s and keys, a harness checkpoint every 10 s; WAL ≈ 5.8 MB per 60 s, 2.34×
the logical bytes). Run bytes were 44× the WAL bytes (total 43–45× the WAL-only figure, target
10×); 90–96 % were level-0 compactions. Random keys make every level-0 run overlap the whole L1
of its tree, so a level-0 compaction of `n` flushes of `f` bytes writes about `n·f + L1`
(L1 ≈ its 32 MiB target in the row tree, a few tens of MB in the key tree), and costs
`1 + L1/(n·f)` per flushed byte. Two rules made `n·f` small:

1. **Every engine checkpoint froze and flushed every non-empty LSM memtable** (`begin_checkpoint`
   froze at `C`; ADR-0014's Decision, "Runs": "a memtable flush is a checkpoint of this
   component"), so the 10-s checkpoints made flushes of about 1.4 MB (both trees): four of them
   (`l0_trigger`) brought 5.5 MB into a compaction that rewrote a 32 MiB L1, about 7 bytes per
   flushed byte in the row tree alone. Without harness checkpoints (flushes by the 60-s age rule,
   4.8 MB each) the same workload wrote 10.2 run bytes per WAL byte (11.2× in total).
2. **Level-0 tombstone push-downs** (GC picking, "Leveled compaction"): a run not at its base
   level with `tombstones ≥ entries / 4` and `max_ts ≤ H` is pushed into the next level when no
   score is due; for a level-0 run that is the compaction of every level-0 run into L1. Every
   flushed key-tree run of this workload is about a third tombstones (inserts put, deletes
   tombstone, updates do not touch the key tree), so each flush was pushed into L1 at once: a
   level-0 compaction of the key tree **per flush** (`n = 1`) instead of per four. Item 8 counted
   4 push-downs among the 10 rewriting compactions of the 60-s run, and 4 of 8 in the 300-s run
   without harness checkpoints (the results give no bytes per kind; with key-tree L1 rewrites of
   a few tens of MB each they are a large share of its 242 MB of compaction bytes).

Neither rule is needed for what it protected: the WAL keeps a small memtable as well as a run
does (bounded below), and the score-picked level-0 compaction takes the tombstones down with
the next flushes anyway (and drops them where they are at their base level).

**Candidates considered.** (a) Checkpoints that do not flush a small memtable (chosen). (b) No
level-0 push-down while the table has write traffic (chosen). (c) An L1 target sized to the
level-0 inflow, or a level-0 trigger by bytes (RocksDB's dynamic level bytes): with (a) and (b)
the level-0 batches of the L1 run are four 60-s flushes, and a smaller L1 moves the cost to
L1 → L2 (one L1 run of a small L1 overlaps all of L2 under random keys); not needed for the
target and not taken. It would also not remove the rate dependence below (a byte trigger cannot
wait for more than `l0_stop` flushes, and the age rule bounds a flush's size by 60 s of writes).
(d) Partial L1 compactions by key range: a level-0 run of random keys spans the whole key range,
so a key-range split of the L1 inputs only splits the same rewrite into steps; not taken.

**Rule A — checkpoints keep small memtables in the WAL.** The ticket **keeps the WAL** (new field
`CheckpointTicket::keeps_wal`; always `false` for full-state authorities) **if and only if** the
active memtable is non-empty and none of these holds:

- the table has **no manifest entry** (its creating `Replace(LsmEntry)` at `C` must name runs
  covering every commit `≤ C`, and `replay_from = C ≥ created_at` stays 13a's entry rule);
- **storage has not started** (recovery's re-persist checkpoint: it names the replayed tail as
  before, so every component reaches `visible_ts` and a second open replays nothing);
- the table has **uninstalled runs** (the edit naming them raises `replay_from` to `C`; rare: a
  creating checkpoint's race, or spills before the re-persist);
- the table holds back at least **`checkpoint_wal_bytes / 2` of WAL**: `wal_now − base ≥
  checkpoint_wal_bytes / 2`, where positions are read from the WAL appended-bytes counter of
  this engine open (`Durable::appended_counter`, the checkpoint task's counter; `LsmEnv::wal`,
  set when the open's WAL is ready; every open builds its own environment, and before that the
  position reads 0, which only replayed memtables see and the re-persist freezes them), and
  `base` is the position at which the table's `replay_from` will stand after this checkpoint's
  frozen flushes: the newest frozen memtable's `freeze_wal` (recorded at its freeze) if one
  exists, else `replay_wal`, the position at which the installed entry's `replay_from` was set
  (raised by every durable flush install to its memtable's `freeze_wal`, and by every checkpoint
  install that raises `replay_from` to its `C` to the capture's position). One atomic read and a
  comparison in the commit section.

If the active memtable is non-empty and does not keep the WAL, it is frozen at `C` (as before).
An **empty** active memtable is never frozen and never keeps the WAL: a ticket with nothing
frozen, nothing uninstalled and an entry is clean and carried with 13a's `RaiseReplayFrom { ts:
C }`, so an idle table's `replay_from` follows the checkpoints. Effects of a ticket that keeps the
WAL:

- It is **clean** unless frozen memtables `≤ C` exist (frozen earlier by the size, age or budget
  rules). The engine carries a clean one forward **unchanged** (the edit `RaiseReplayFrom { ts: 0,
  next_sequence: 0 }`, a no-op under its `max` rules, also when a flush install of the table
  lands between the capture and the install). A dirty one's `write_checkpoint` flushes its frozen
  memtables `≤ C` oldest first with their own installs (unchanged; each raises `replay_from` to
  its `freeze_ts`) and then returns the same no-op edit instead of `RaiseReplayFrom { ts: C }`.
  If the checkpoint fails, the flushes it ran stay installed (as before) and the entry is
  unchanged.
- The table's `replay_from` stays at the `freeze_ts` of its newest flushed memtable, so the
  manifest's `min_replay_from` (13a: the WAL cleanup's bound and the pre-replay lease's input) is
  below `C` and the WAL after it is kept; the entry's rule "the WAL after `replay_from` holds
  exactly what the memtables held" is unchanged. Recovery replays the held commits per table from
  its `replay_from`: 13a's replay starts at `min_replay_from` with the catalog of the system
  file's history at that point, compares catalog records at or below `checkpoint_ts` with the
  history and applies a commit's mutations only to tables with `replay_from < ts` (recovery
  matrix case "system ahead of every table"); `plan` requires only `replay_from ≥ created_at`,
  which held entries meet (created at a `C ≥ created_at`, never lowered).
- **The no-op rule** (a checkpoint at the current manifest's `checkpoint_ts` with only clean
  tickets installs nothing) is unchanged and stays exact: with no commit since that manifest, a
  held table's state and entry are the ones it names.
- **WAL retention bound.** After a checkpoint at `C` installs, every LSM table with an entry
  either has `replay_from ≥` the newest freeze point flushed by it (and, if its memtable was
  frozen at `C`, `replay_from = C`), or held back less than `checkpoint_wal_bytes / 2` of WAL at
  the capture, measured from where its `replay_from` stands. With the checkpoint task (a
  checkpoint once `checkpoint_wal_bytes` were appended since the last capture), the WAL that LSM
  memtables hold back is therefore below `1.5 × checkpoint_wal_bytes` plus one segment, the
  frames appended during one checkpoint and the frames in flight when a position is read (the
  WAL appended-bytes counter is one engine-wide atomic read `Relaxed`, so a position may lag
  appends of other threads by the frames they are writing; code review of item 9, L2) (before:
  `checkpoint_wal_bytes` plus the same), and the
  age rule still flushes every memtable at most `max_memtable_age` after its first entry. Without
  an executor and without caller checkpoints nothing bounds the WAL, as before. Entry-less tables
  are unchanged (their WAL is kept from `created_at` until the creating checkpoint).
- **Recovery reads more WAL.** A reopen replays at most the bound above for LSM tables (memory
  unchanged: one segment at a time, spills at `memtable_bytes`). Records in `(min_replay_from,
  max replay_from]` must be intact: 13a's replay already fails with `WalCorrupted` rather than
  truncating (`StopBefore`) when a bad record lies at or below some component's `replay_from`, and
  with held tables such records live longer before their segment is deleted (a damage there that a
  forced flush would have made irrelevant now fails the open; recovery test below).
- **Caller-driven `checkpoint()`** no longer flushes a small LSM memtable. New public
  **`Engine::checkpoint_flushing()`** freezes every LSM table's active memtable (one
  maintenance-priority commit-section step each) and then checkpoints, so every LSM `replay_from`
  reaches the checkpoint (before a backup, a shutdown, or a measurement that reopens and reads
  runs); `checkpoint()`'s documentation states the replay bound. Tests that need a checkpoint to
  flush use it (or `lsm_freeze`), and assert that the flush happened (`LsmStats::flushes`, run
  ids), listed in the implementation notes. Item 8's `lsm-reads` setup uses `checkpoint_flushing()`, so it still measures runs, not
  memtables replayed at the reopen. (The 4× run has no post-load checkpoint, so nothing changes
  there; the implementation changed the V4 memory run's post-load checkpoint instead, which
  frees the loaded WAL; corrected in the code review of item 9.) The 4× run's workload phase has no harness checkpoints (the checkpoint
  task only), so the bound above applies to its reopen.
- ADR-0014 (Decision, "Runs") "a memtable flush is a checkpoint of this component" still holds:
  a flush is the only thing that moves an LSM table's `replay_from` past data; an engine
  checkpoint is no longer always a flush. ADR-0018's "when authorities hold back retention, the
  checkpointer checkpoints them" holds with this reading: a held memtable is below the bound,
  and above it the checkpoint flushes it (ADR-0018 amendment note).

**Rule B — no level-0 push-down under write traffic.** GC picking (`Picker::pick_with(levels, H,
config, traffic)`) skips the push-down of level 0 (the compaction of every level-0 run into L1,
picked for a tombstone-heavy level-0 run) while the **tree** has write traffic — the tree's part
of the active memtable or of a frozen memtable holds an entry (row versions for the row tree, key
entries for the key tree), read from the published root at pick time; amended by the code review
of item 9 (M1): the first version read the table's flag for both trees, so update-only traffic,
which flushes no key-tree run, held a key-tree push-down back indefinitely — unless that
push-down is a trivial move (nothing overlaps in L1: it rewrites nothing). Push-downs from
levels ≥ 1, GC rewrites (all levels, level 0 included) and score-picked compactions are
unchanged; `Picker::pick` is `pick_with(.., false)`.

- **Base-level tombstone rule:** unchanged. Rule B only removes a compaction choice; every
  compaction that runs applies the same drop rule with the same base-level check.
- **GC termination:** with `traffic = false` picking is unchanged, so the termination argument
  (module documentation of `compact.rs`: `Σ (LEVELS − level)` over entries strictly decreases)
  holds as before. With `traffic = true` the candidates are a subset of the same ones, each
  compaction still decreases the potential, so picking ends too (level-0 tombstone-heavy runs may
  be left). When the writes stop, the age rule freezes the active memtable within
  `max_memtable_age` and the storage task flushes it; then the table has no traffic and the
  level-0 push-downs resume, so the settled state is the one before (proptest, below).
- **Stall bounds:** level 0 is bounded by the score rule (`l0_trigger`) as before; a level-0 run a
  push-down would have taken leaves with the next level-0 compaction of its tree, at most
  `l0_trigger − 1` flushes **of that tree** later, or by the push-down once the tree has no
  traffic (a tree without flushes has no traffic, so it is never held back; when the writes
  stop, the age rule's flush ends the traffic within `max_memtable_age`). `l0_stop` and the
  help path are unchanged.
- **Space:** tombstones of level-0 runs wait for the next level-0 compaction instead of a
  push-down; they are about a third of a key-tree flush, a small fraction of the tree.

**What does not change:** the run format, the manifest edits (no new `ComponentEdit`), flush and
compaction steps and installs, the drop rules, recovery's algorithm, the size, age and budget
rules, the write stall and help, the lock order (the capture reads `durability` and the root
before taking the writer, not nested), and the commit section's work (one atomic read and a
comparison per capture, one atomic read per freeze).

**Measurement (exit criterion 11).** With rule A the L1 run flushes once per 60 s (the age rule),
so a level-0 compaction of a tree comes every four flushes and costs about one L1 of that tree:
the cost arrives in lumps a 60-s window may or may not hold, and the window's end leaves work
owed. The harness therefore reports, besides item 8's figure, a **debt-inclusive** figure: after
the window it runs `checkpoint_flushing()`, compacts every level-0 run of both trees into L1
whatever the score (doc-hidden `lsm_drain_level0`, `Picker::level0`), settles the storage until
nothing is due and checkpoints, and adds every file and manifest byte written meanwhile to the
numerator (logical bytes unchanged). That bounds the owed **level-0** work from above (the
window started with storage settled, no score due, but level 0 not drained). It is not strictly
an upper bound of all owed work (code review of item 9, M3): deeper levels' compactions are
counted only once a score reaches 1 (the settle), so the amortized share of L1 → L2 and deeper
merges that the window's bytes will cause later is not charged. **Start phase** (same review):
after the setup's settle every run starts with three level-0 runs per tree, so the 600-s runs
shared one point of the level-0 cycle; the latency run's `--l0-phase K` (K flushing rounds before
the window) varies it, and the criterion is re-measured with K = 1, 2, 3. The criterion is judged on the
debt-inclusive figure over 600-s windows (2.5 level-0 cycles per tree), `rizzdb-experiment latency
--seconds 600 --storage lsm` (the item 8 harness and workload, 10-s harness checkpoints,
`LsmConfig::standard()`, release), three runs, each **≤ 10 × WAL / logical**. Item 8's 60-s
command is re-run three times and reported with both figures (its debt-inclusive figure charges
a whole drain to one minute of writes, so it overstates; its plain figure depends on whether a
level-0 compaction lands in the window). The item 8 binary is run once at 600 s for the before
figure at the same window. The change of window (60 s in item 8) is recorded as a decision for
the P1 joint review.

**Known limitation (rate dependence; open for Phase 17).** Rule A makes a flush hold up to 60 s of
writes, so the cost per flushed byte is `1 + L1/(4f)` with `f` the 60-s flush: at a tenth of the
L1 run's rate a flush is a tenth of the size and a level-0 compaction rewrites the same L1 for a
tenth of the data. Write amplification then still follows the database's L1 size at low write
rates (in bytes per second it is small: one L1 rewrite per four minutes per tree). Measured and
reported with one 600-s run at 100 commits/s and one at 2 M rows (no target); a remedy (a longer
age for memtables whose WAL is small, or tiering of level 0) is a Phase 17 candidate. Forward
note for Phases 14 and 16: held tables replay their WAL tail across later catalog changes and
representation checkpoints, so their designs must keep `replay_from < checkpoint_ts` working.

### Memory budget

`LsmConfig::memory_budget` (default 256 MiB) is split: `write_buffer_bytes` = 1/4 (all
memtables, active and frozen, of every LSM table), block cache = 1/2, run metadata (pinned index,
filter, properties) = 1/4, reported (`LsmStats::metadata_bytes`) and not enforced in 13b (about
1.3 B per key for the filter and 0.8 % of the data for the index at the defaults). Its **ceiling
is recorded** (review 13b-14): the 4× run asserts `metadata_bytes ≤ memory_budget / 4` at every
sample and records the maximum. **Recovery memory:** replay reads one WAL segment at a time (13a),
so with LSM tables `durable.segment_size` is capped at `max(1 MiB, memory_budget / 16)` (the
engine lowers a larger configured value and reports it); the 4× criterion is checked during the
reopen's replay too. `memtable_bytes` = `min(16 MiB, write_buffer_bytes
/ 4)`. Not counted: derived representations (in memory until Phase 14), the recent-change table,
the registry, the catalog and transient I/O buffers, which the 4× run's 64 MiB allowance covers
(it runs without representations).

### Concurrency

**Lock order (complete, 13b; ranks of 13a's total order):** checkpoint-run mutex → commit mutex
(capture) → store lock → authority lock (`LsmShared::writer`) → `LsmShared::install` → root cell
(leaf); checkpoint-run mutex → table `flush` mutex (one at a time) → manifest mutex → `install` →
root cell; storage task: `flush` mutex → manifest mutex → `install` → root cell for **every**
flush install (step 4's durable install and step 0's in-memory install alike; review 13b item
1/spec, finding 2) and for a flush's id allocation, and a forced checkpoint is
started **without** any `flush`, compaction or LSM lock held (checkpoint-run → `flush`, never the
reverse); compaction: per-tree compaction mutex → manifest mutex → `install` → root cell (the
compaction and `flush` mutexes share a rank and are never held together); maintenance-priority commit-section steps (freeze by age or budget,
memtable run-merge install): commit mutex → writer → `install`. Leaves: root cells, cache shards,
retire queue. Nothing that holds the manifest mutex or a `flush` mutex takes the commit mutex; the
commit section takes `install` only for O(frozen) work.

**What the commit section does for an LSM table:** memtable appends, a seal of ≤ N entries, at
most one freeze (O(frozen ≤ 2)), one root publication (O(1)) — **no I/O and no reads**. Enforced in
debug test builds by `CheckedVfs` (`rizzdb-txn::checked_vfs`), which wraps the engine's `Vfs` and
panics on any operation inside the commit section (Phase 10's thread-local flag) on a file whose
name does not start with `wal-` (the WAL append, sync and rollover are the commit section's only
I/O by design; ADR-0003). Release builds count such operations in `LsmStats::section_io`
(expected 0, asserted by the latency run).

**Lock classes:** new `LockClass::Lsm` for `install` and the LSM root cells (work: runs or frozen
entries copied per install; ≤ N asserted). The writer mutex is `Authority` (commit section only,
reports no work). Cache shards and the retire queue are untimed leaves.

**Publication protocols** (loom models through the `sync` shim, abstract sources):

1. `loom_lsm_reader_sees_frozen_or_flushed`: reader (registry `visible_ts` → `applied` → root →
   point read at `T`) against a commit that freezes and a flush install: the reader always finds
   the committed entry (in the active memtable, the frozen one or the L0 run), never none. Must
   fail if the flush publishes the run after removing the frozen memtable in two swaps.
2. `loom_lsm_install_never_loses_a_commit`: commit publication (writer → `install` → root) against
   a compaction install (`install` → new `Version`): the final root holds the latest memtable and
   the new version; no reader sees a root missing an entry `≤ applied`. Must fail if the installer
   builds its root from a root loaded before taking `install`.
3. `loom_lsm_excluded_reader_never_returns_gc_data`: the Phase 10 read-guard model with a
   compaction that drops a version below the published horizon. Must fail without the leave check.
4. `loom_run_file_deleted_only_when_unreachable`: readers holding roots, a compaction install,
   handle drops and `cleanup`: no read of a deleted file. Must fail if `Drop` deletes the file
   directly.
5. `loom_stall_wakeup_is_never_lost`: a stalled committer (read generation, check rule, wait)
   against a flush install (clear the condition, bump generation, notify): the committer always
   proceeds. Must fail if the waiter checks the rule without the generation (review 13b-12).
6. `loom_retained_values_capture_is_covered`: `retained_values` (load `applied`, then root)
   against a commit publication: the values reflect every commit `≤` the returned
   `applied_through`. Must fail with the root loaded first (review 13b-7).

### Phase 11 open items

- **`Commit` hold maxima of 15–38 ms** (every mode, the control included, unattributed). The
  commit guard gains an **anatomy** of the longest hold in each measurement window: the durations of
  `validate_and_assign`, the WAL append, the WAL sync, the authority apply, the synchronous apply,
  the subscription push and the publication (clock reads as measurement, lock statistics on only).
  Leading hypothesis to test first, with a control run: `SimVfs` keeps each file in one `Vec<u8>`
  (`current` and `durable`), so appending to a 64 MiB WAL segment reallocates and copies up to
  32 MiB inside the WAL append, and a sync extends `durable` the same way; if the anatomy puts the
  maxima in the append or sync and a run with 1 MiB segments removes them, `SimVfs` stores file
  contents in fixed 64 KiB pages (no whole-file copies), a `rizzdb-log` change made in item 2b. Other
  causes found by the anatomy are fixed if they are engine code, else recorded with their evidence.
- **Forced follower-registration tail** (projections; Phase 11 measured at most 3 300 entries,
  test bound 20 400): unchanged here. The LSM authority has no generation swaps, followers or
  handover attaches: its commit-section steps are O(1) or O(frozen). Phase 14 rewrites the
  projection build path (persisted segments) and revisits the cap there.

### Configuration

```rust
pub enum RowStorage { Lsm, Reference }                 // EngineConfig::row_storage, default Lsm
pub struct LsmConfig {                                 // EngineConfig::lsm
    pub memory_budget: u64,            // 256 MiB
    pub block_bytes: usize,            // 4 KiB
    pub bloom_bits_per_key: u32,       // 10
    pub run_target_bytes: u64,         // 8 MiB
    pub level_base_bytes: u64,         // 32 MiB
    pub level_ratio: u64,              // 10
    pub l0_trigger: usize,             // 4
    pub l0_stop: usize,                // 12
    pub max_frozen: usize,             // 2
    pub max_memtable_age: Duration,    // 60 s
    pub checkpoint_wal_bytes: u64,     // 64 MiB
    pub stall_timeout: Duration,       // 60 s
    #[doc(hidden)] pub memtable_bytes: Option<usize>,   // tests: override the derived value
}
```

`columnar_tables` (the Phase 8 test authority) is unaffected: those tables stay full-state.

### Dependencies

**No new dependency.**

- **Hash:** the Bloom filter is a persisted format, so its hash must never change across
  versions or platforms. `std`'s `DefaultHasher` is explicitly unstable; `xxhash-rust` or
  `twox-hash` would pin a crate for 60 lines of a public, frozen algorithm. XXH64 is implemented
  in `rizzdb-lsm::hash` and tested against the specification's vectors.
- **Bloom filter:** `bloomfilter` hashes with randomly keyed SipHash (not persistable);
  `fastbloom` does not specify a stable serialized format. The filter is about 150 lines.
- **Cache:** `lru`/`moka` would work, but the cache needs byte charges, file eviction and loom-free
  simplicity more than throughput; about 200 lines in-house, `std::sync::Mutex` only.
- **Streaming CRC:** the existing `crc32c` crate's `crc32c_append`.

### ADR amendments on acceptance

ADR-0014 is accepted with these clarifications (recorded in its `Amendments` section in the
approval commit):

1. **Two trees per table** (row and key) in one authority component, frozen, flushed and published
   together, compacted independently; the key tree maps keys to `RowId`s (shared with Phase 15).
2. **Memtable** = the Phase 11 delta log over an empty segment (row tree) and a key log with the
   same single-writer discipline; one root per table published per commit; a root-publication
   mutex (`install`) serializes the writer and the installers.
3. **Entries** sorted by key ascending and `commit_ts` descending; runs with 4 KiB blocks carrying
   CRCs, an index of last keys, one Bloom filter per run (in-house XXH64, 10 bits per key) and
   properties; no compression in P1.
4. **Leveled compaction** with L0 trigger 4 (stop 12), ratio 10, L1 32 MiB, 7 levels; an L0
   compaction takes every L0 run; outputs split only between keys; trivial moves only for runs
   without shadowed entries or tombstones; GC compactions for runs whose old versions no longer
   move down.
5. **Drop rule horizon** = the version horizon GC published, read once at flush or compaction
   start; no maintenance pin.
6. **Block cache** holds decoded data blocks; index, filter and properties are pinned per run.
7. **Authority reads are fallible** (`StorageCorrupted`, `Io`); writes stall before the commit
   section (`WriteStalled` after `stall_timeout`).
8. **Retained bytes** from the superseded lengths the transaction knows, in a bucketed prefix log.
9. **The flushing rule** of ADR-0017 is met by size- and age-based flushes (60 s).
10. **The reference authority** stays an engine configuration and the oracle; new tables are LSM
    tables; existing full-state tables stay on the reference authority (mixed databases).
    **Conversion of existing tables is deferred** (later phase or P2; P1 joint-review item).
11. **No I/O but the WAL in the commit section**, asserted by a checking `Vfs` in debug test builds.

With work item 9 (agent judgment, delegated 2026-11-02; recorded in the ADR's amendment note):

13. **Engine checkpoints do not force the flush of a small LSM memtable.** The WAL keeps it: the
    table's `replay_from` stays at its newest flushed freeze point. A checkpoint freezes the
    memtable only for a table without an entry, before the storage starts (recovery's
    re-persist), with uninstalled runs, or when the table holds back `checkpoint_wal_bytes / 2`
    of WAL; `Engine::checkpoint_flushing()` flushes every memtable. Narrows the Decision's
    "a memtable flush is a checkpoint of this component" ("Runs"): a flush is still the only
    thing that raises an LSM table's `replay_from` past data, but an engine checkpoint is no
    longer always a flush (with an ADR-0018 amendment note on "WAL retention").
14. **No level-0 tombstone push-down under write traffic.** GC picking pushes level 0 down only
    while the tree's part of the memtables is empty (per tree since the code review of item 9,
    M1) or when the push-down is a trivial move; under traffic the level-0 score takes it down
    (amends amendment 4's GC compactions).

## Test plan

| Test | Kind | Proves |
| --- | --- | --- |
| Key encoding: byte order of `encode_pk` equals `Value` order for `Int64`, `Bool`, `Text` | proptest | 1, 2 |
| XXH64 against the specification's vectors; Bloom: no false negatives, measured FP rate within 0.5–1.5 % at 10 bits per key | unit + proptest | 2, 9 |
| Run format: random entry sets round-trip through writer and reader (point reads, cursors from every position); every truncation, bit flip in a block, meta region or footer → `StorageCorrupted` or a `FileRef` mismatch naming the check; decoder total on random bytes | proptest + fuzz | 2, 4 |
| `RunRef` cross-check: a manifest whose `RunRef` disagrees with the run's properties fails `open` | unit | 4 |
| Block cache: LRU order, byte charges, eviction of a file, hit/miss counts; a reader keeps an evicted block | unit | 5 |
| Delta-log additions: `newest_at`, `versions_of`, `cursor` against the oracle `DeltaStore` on random histories with seals and run merges; key log against a `BTreeMap` model | proptest | 2 |
| Tree level: random puts and tombstones, freezes, flushes, compactions (merge, trivial move, GC compaction) at random points with random horizons; every point read and cursor at every `T ≥ H` equals a model of versions; the source order invariant holds after every install; dropped entries are exactly those the rule allows | proptest | 2 |
| Authority equivalence (`LsmAuthority` vs `RefAuthority`, exit criterion 2) | proptest | 2 |
| Model differential suites (row and query) with `RowStorage::Lsm` and tiny settings, with random `maintain_storage` steps; LSM engine vs reference engine on identical histories | differential | 1 |
| Crash at every operation of: a flush; a compaction (merge, trivial move, GC); a checkpoint with frozen memtables and one clean table; a recovery that spills during replay and its re-persist; a lease extension under compaction (`SimVfs`, tiny settings); then a second recovery and the directory check | crash | 4 |
| Crash loop `--storage lsm` (20 iterations; memtable 4 KiB, run target 16 KiB, L0 trigger 2), with the shadow validator, the interleaving hook (commits and GC between checkpoint chunks and between flush and compaction steps) and, after every install, the content check: the installed runs alone (no memtable) read at the entry's `replay_from` equal the validator's state there (the validator keeps per-row version chains in this harness, `ShadowValidator::state_at`) | crash | 3 |
| Process-kill test with LSM tables (tiny settings so flushes and compactions run constantly), 20 iterations | crash | 3 |
| Read errors: a block corrupted on disk → `get` returns `StorageCorrupted`, the engine is not poisoned, other tables answer, the tree's compaction stops (`corrupt_trees`); a build reading it backs off | integration | 4 |
| Write stall: a storage task held (manual executor) → commits wait, `WriteStalled` after `stall_timeout` (`SimClock`); without an executor the committer helps and the commit succeeds | integration | 5, 6 |
| Age rule: a memtable with one entry is frozen and flushed after 60 s (`SimClock`), so its WAL is released | integration | 3 |
| `CheckedVfs`: a test-only hook that reads a run in the commit section panics in debug builds; every other test runs with the wrapper | unit + all | 6 |
| Work bound with LSM tables (flushes, compactions, run merges, a checkpoint, reopen): `max_work ≤ 1 024` for every class but `Commit`; `Lsm` install work ≤ N; freezes O(frozen) | CI | 6 |
| Loom models 1–4 | loom | 7 |
| Larger than memory (`rizzdb-experiment larger-than-memory --dir <dir> --budget 64MiB`): rows are a deterministic function of `(key, version)`, so the expected row of every read is recomputed (a 16-byte digest per key in a file outside the database for deletions and versions, streamed, not in memory); heap sampled every second; reopen and full verification | manual + nightly | 5 |
| Latency run `--storage lsm` (three runs, commit anatomy) | manual + nightly | 8 |
| LSM vs reference reads (`rizzdb-experiment lsm-reads`): point by key and by `RowId`, `RowId` ranges of 100 and 10 000, key ranges of 100, warm and cold cache | manual | 9 |
| Existing suites with `RowStorage::Lsm` default; correctness run (10 min); CI job with `RIZZDB_LSM_TINY=1` (every `LsmConfig::default()` tiny: memtable 4 KiB, run target 16 KiB, L0 trigger 2) over the whole workspace, threaded stress tests included | existing + CI | 10 |
| Table created after the manifest: freeze it, crash at every operation of the forced checkpoint and its flush; no flush install edits a missing entry | crash | 4 |
| Replay spill: a long WAL tail spills runs during replay; `StopBefore` on a later bad record leaves the pre-recovery manifest until the re-persist; crash during replay → orphans only | integration + crash | 4 |
| Mixed database: a P0 fixture and a 13a database opened with `RowStorage::Lsm`, new LSM tables beside the full-state ones; the model differential suite and the reference engine on identical histories; crash at every operation of a checkpoint that writes both kinds; reopen | differential + crash | 1, 4, 10 |
| Spill → re-persist → reopen: a WAL tail longer than several memtables spills during replay; after the re-persist every spilled run is named in the manifest; a second reopen replays nothing and reads equal the model | integration | 4 |
| Table without an entry, no executor: a freshly created table with tiny memtables takes thousands of commits without a stall (in-memory installs only; WAL retention unchanged); the next checkpoint creates the entry with one `Replace(LsmEntry)` naming every uninstalled run with `freeze_ts ≤ C`; a run flushed in memory between that capture and its install is named by the table's next flush install; crash at every operation before and during that naming checkpoint → recovery replays the data, uninstalled runs deleted as orphans | integration + crash | 4, 5 |
| Re-persist gate: a crash at every operation between `end_replay` and the re-persist install; no storage step, task or help runs before it (assertion) | crash | 4 |
| Storage kind: `CreateTable` round-trips `kind_version` 2 with both kinds; a `kind_version` 1 record replays as the reference authority; a table created in a replayed tail under `RowStorage::Reference` config keeps its LSM kind (and opens with `Unsupported` as stated) | unit + integration | 10 |
| Replay freezes: budget and age triggers are off during replay; spills only at `memtable_bytes` | unit | 5 |
| Compaction mutex: two storage steps (task and helper) on one tree continue one compaction, never two | integration | 2 |
| `get_by_key` horizon load order: a deterministic hook runs a compaction between the miss and the horizon load | integration | 2 |
| GC termination: after random histories with no further writes, repeated GC picking ends (no candidate) and every droppable tombstone at its base level is gone | proptest | 2 |
| Stall help: without an executor, a committer stalled by L0 runs completes after a bounded help; with a held task, `WriteStalled` after the timeout; help-path latency recorded | integration | 5 |
| `get_by_key` under an excluded pin: a compaction drops the row version below `T` → `SnapshotTooOld`, never `StorageCorrupted`; with a live pin a crafted miss → `StorageCorrupted` | integration | 2 |
| More than `max_frozen` frozen memtables (age, budget and checkpoint freezes while committers stall): reads exact, flushes oldest first | integration | 2 |
| Retained log coarsening with a cap of 8: bounded holds, the undercount bound | unit | 2 |
| Corrupt tree: commits to that table fail fast with `StorageCorrupted`; other tables commit; the global write-buffer rule ignores it | integration | 4 |
| Loom models 5 and 6 | loom | 7 |
| Checkpoints keep small memtables (work item 9): after the storage starts, a checkpoint leaves a small active memtable of a table with an entry active (ticket clean, `keeps_wal`), carries the entry unchanged and keeps its WAL; it freezes when the table has no entry, has uninstalled runs, before the storage starts (the re-persist), and once the table holds back `checkpoint_wal_bytes / 2` of WAL measured from its `replay_from`'s position (also when the memtable's first entry came late after a flush); an empty memtable never keeps the WAL (an idle table's `replay_from` follows the checkpoints); a held table's frozen memtables `≤ C` are flushed with their own installs and the entry stays below `C`; a flush install between a held ticket's capture and install (the no-op edit applied to the newer entry); a failed checkpoint with a held ticket leaves the entry and the WAL; a checkpoint at an unchanged state with a held table installs nothing; reopen after a held checkpoint equals the model; `checkpoint_flushing()` raises every LSM entry to `C` | unit + integration | 11, 4 |
| WAL retention with held memtables: with the checkpoint task and `SimClock` (no age flush), a table whose first write comes just after a checkpoint beside a heavily written one: the WAL kept stays below `1.5 × checkpoint_wal_bytes` plus a segment and the frames of one checkpoint | integration | 11 |
| Crash at every operation of a checkpoint in a mixed database with a held LSM table (catalog records — a `CreateTable`, a `CreateIndex` — between its `replay_from` and the checkpoint), a table frozen by the WAL bound, a full-state table and a clean table, with commits interleaved (checkpoint hook): recovery equals the model at the recovered `visible_ts`, every acknowledged commit present, a second recovery leaves exactly the referenced files | crash | 4, 11 |
| A record that fails validation between a held table's `replay_from` and the manifest's `checkpoint_ts` fails the open with `WalCorrupted` under `StopBefore` (not truncated): 13a's rule, tested at the log level (`stop_before_cannot_drop_a_record_a_component_holds`) | integration | 4, 11 |
| The engine differential suites with a random small `checkpoint_wal_bytes` per history (held and WAL-bound checkpoints mixed) | differential | 1, 11 |
| No level-0 push-down under traffic (work item 9): the tree-level proptests with a random `traffic` flag (reads equal the model; under traffic level 0 is rewritten into L1 only by its score); GC termination with `traffic` (picking ends, only level-0 tombstone-heavy runs may remain), then without it (no candidate left); a deterministic case: a tombstone-heavy level-0 run over an older run is not pushed down under traffic, is merged by the level-0 score (its tombstone dropped at the base level), and is pushed down once quiet; a level-0 push-down without L1 overlap is a trivial move also under traffic; through the authority: a table with a tombstone-heavy flushed key run and key entries in its memtable picks no push-down, after the next flush with no writes it does, and an update-only memtable (row-tree traffic) does not hold the key tree's push-down back (review of item 9, M1) | proptest + unit + integration | 2, 11 |

The 4× run does not use the shadow validator (its `DurableState` would hold the whole table in
memory); its row-level checking is replaced by the digest check and by recovery's validation at
the reopen. Every other harness keeps the validator (Phase 10 rule).

## Open questions

None. Decided by agent judgment (P1 delegated by the user, 2026-11-02):

1. **New crate `rizzdb-lsm`** for files, trees and compaction, free of transactions and locks; the
   authority adapter in `rizzdb-txn`.
2. **Row memtable = the Phase 11 delta log** over an empty segment (typed values, deduplicated
   text) rather than a map of `Row`s: one structure, already loom-modelled and proven against an
   oracle; four read methods added.
3. **Key memtable = a key log** with the delta log's discipline for byte keys (the delta log's
   index is keyed by `u64`).
4. **One root per table** for both trees, published per commit under an `install` mutex that the
   installers share (O(1) for commits).
5. **Run format** without compression or prefix compression (measure first); per-block CRCs;
   pinned index and filter.
6. **In-house XXH64 and Bloom filter** (persisted format must be ours and frozen); **in-house
   block cache**. No new dependency.
7. **Leveled parameters** as LevelDB's defaults scaled to a larger memtable; L0 compactions take
   every L0 run (keeps the source order invariant trivially).
8. **Drop-rule horizon read at start**, no pin (inputs are immutable files).
9. **Fallible authority reads** and two new errors, rather than panicking or poisoning on a read
   error.
10. **Write stalls before the commit section**, with help-inline when no executor runs and a
    timeout error.
11. **Retained bytes from `Applied::prev`** in a bucketed log with a hard memory cap.
12. **Flushing rule** satisfied by size and age flushes (no pin-driven flush is needed).
13. **One storage task per table** plus a checkpoint task by WAL volume; GC stays caller-driven.
14. **`RowStorage::Lsm` default for new tables**, the reference kept as configuration and oracle;
    **no conversion of existing tables in Phase 13** (second review: scope cut; mixed databases
    supported and tested). Deferred to a later phase or P2 and listed for the P1 joint review.
15. **`Vfs::open_read`** for shared read handles, and deferred file deletion through the retire
    queue (no reliance on unlink semantics).
16. **`CheckedVfs`** to make "no I/O but the WAL in the commit section" a tested invariant.
17. **The 4× run verifies by recomputation** instead of the shadow validator.
18. **Phase 11 open items:** the `Commit` maxima get an anatomy and a `SimVfs` hypothesis test in
    this phase; the forced registration tail stays (projections; Phase 14).

### Open items carried from 13a

- **Resolved** (decided by agent judgment (delegated 2026-11-02)): see the resolution after the
  item.
- **`AddL0Runs` on a table without an entry** (code review of 13a item 5b, low): 13a's
  `ComponentEdit::AddL0Runs` creates the LSM entry for a table that has none, but 13a's
  `plan` entry checks (`check_entries`) and `EngineReplay::open` iterate the catalog at the chosen
  manifest's `checkpoint_ts` and require every table created at or before it to have an entry
  (and every entry to be such a table). 13b must reconcile the two before item 5: entries are
  created **only through a checkpoint install** (the round-3 fix for entry-less tables: their
  in-memory flushes install nothing durable, the next checkpoint names every uninstalled run in
  one `AddL0Runs` together with the system entry at `C`), so no manifest names a table entry
  whose table the history at `checkpoint_ts` lacks, nor omits one it has.

  **Resolution.** `AddL0Runs` applies **only to an existing LSM entry**; 13a's
  `ComponentEdit::apply` is changed in item 5 to reject it on a missing entry, and to accept
  `Replace(TableComponent::Lsm(_))` only on a missing entry (still rejected over any existing
  entry; a full-state `Replace` over a full-state or missing entry is unchanged). A table without
  an entry gets its first LSM entry only from a **checkpoint install** (`Replace(LsmEntry)`,
  `replay_from = checkpoint_ts = C ≥ created_at`) naming the runs flushed so far with `freeze_ts ≤
  C`; until then its runs live only in the in-memory `Version` (flush step 0), are orphans at
  recovery, and their data is replayed from the WAL. Consistency checks:
  - **13a recovery** (`plan`'s `check_entries`, `EngineReplay::open`): every manifest is written by
    a checkpoint (system entry and catalog at `C`) or by a flush/compaction install, which only
    edits existing entries. A checkpoint's capture holds a ticket for exactly the tables of the
    catalog at `C`; every entry-less one is dirty (`needs_write`) and receives its `Replace` in the
    same install, and no table created after `C` gets one. So every manifest has an entry for
    exactly the tables created at or before its `checkpoint_ts`, each with `replay_from ≥
    created_at`, as `plan` requires. A flush install between two checkpoints keeps
    `checkpoint_ts` and the set of entries unchanged.
  - **Flush step 0 / the round-3 rule** (13b-3.1): unchanged in substance. Entry-less flushes write
    no manifest, raise no `replay_from` and keep the WAL from `created_at` (the manifest's
    `checkpoint_ts < created_at` already keeps it); no checkpoint runs inside `commit()`.
  - **The race the resolution exposes:** the storage task may flush, in memory, a memtable frozen
    after `C` while the creating checkpoint is between capture and install. Its run has `min_ts >
    C` and cannot be named by an entry with `replay_from = C`, so it stays in
    `LsmShared::uninstalled`, and the table's next install (a flush's `AddL0Runs`, or the next
    checkpoint's) names it before its own runs, oldest first. Without this, a flush raising
    `replay_from` past it would lose its data at recovery. Compactions still wait until the table
    has an entry **and** no uninstalled runs. Three rules close the window (agent code review of
    13b item 1 and this resolution, decided by agent judgment, delegated 2026-11-02; details in
    "Durability methods"):
    1. **Uninstalled runs make a ticket dirty** (`dirty = needs_write() || !frozen.is_empty() ||
       !uninstalled.is_empty()`), and a dirty table with an entry and nothing frozen `≤ C` returns
       `AddL0Runs { uninstalled ≤ C, ts: C }`; so a later checkpoint never carries such a table
       forward as clean past runs no manifest names. `AddL0Runs` skips runs the entry already
       names and moves `live_bytes`/`next_sequence` only at `ts ≥ replay_from` (a flush of the
       table may install between that checkpoint's write and install).
    2. **Step 0's in-memory installs take the manifest mutex** and decide "entry → `AddL0Runs`,
       else in memory" under it, so they never interleave with `installed`; `installed` is the
       only place runs leave `uninstalled`.
    3. **Flush outputs are allocated and owned by the flush** (`flush_state`), never recorded in a
       checkpoint's `ComponentFiles::created`; a failed checkpoint therefore never retires a run a
       flush installed (durably or in memory), and an entry-less table's runs flushed by a failed
       checkpoint stay uninstalled for the next one.
  - **Replay spills** of a table created in the replayed tail are named by the re-persist's
    `Replace` at `visible_ts`; spills of tables with entries by `AddL0Runs` (unchanged).

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer
`Work-Item: phase-13b/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Fallible authority reads (`Result` on every read method and caller: `txn.rs`, `authority.rs`, `reference.rs`, `columnar.rs`, `handover.rs`, `index.rs`, `projection.rs`, `lib.rs`, query crate adapters), `Error::StorageCorrupted`, `Error::WriteStalled` in `rizzdb-core`; `Txn::prepare`'s error paths | Existing tests pass; a test authority that fails a read surfaces the error through `Txn`, a build and an index prune without poisoning | 13a/6 | Reviewed | 8f3f042, b3834e2 |
| 2 | `rizzdb-lsm` crate: `key.rs`, `hash.rs` (XXH64), `bloom.rs`, `run.rs` (writer, reader, `RunHandle` with pinned meta), `Vfs::open_read` on both `Vfs` implementations with the contract test (`rizzdb-log` `vfs.rs`, `sim.rs`, `tests/vfs_contract.rs`) | Key, hash, Bloom and run-format rows of the test plan | 13a/1 | Reviewed | db81f75, 6e9220c |
| 2a | Commit-section anatomy (longest hold per window, per pipeline phase) in the commit guard and the latency run; latency runs record the segment size; the `SimVfs` reallocation hypothesis tested with a 1 MiB-segment control run on the reference authority | The Phase 11 `Commit` maxima attributed with evidence (or the hypothesis rejected with it), recorded in the results draft | 13a/6 | Reviewed | 2798e1d, faa54dd, 9acf2d8 (docs); review a483104, a4b28bf, docs commit "Phase 13b items 2a, 2b and 8 reviewed" |
| 2b | If item 2a confirms the hypothesis: `SimVfs` file contents in 64 KiB pages (`sim.rs`), anatomy re-run | No whole-file copies in `SimVfs` (unit test on allocation counts); the maxima re-measured | 2, 2a | Reviewed | 07587dd, 9acf2d8 (docs); review a483104, docs commit "Phase 13b items 2a, 2b and 8 reviewed" |
| 3 | `rizzdb-lsm` `cache.rs` (block cache) and `keylog.rs`; `rizzdb-column` delta-log additions (`newest_at`, `values`, `versions_of`, `cursor`, `heap_bytes`; `SetOnce`/`Arena` public) | Cache, delta-log and key-log rows | 13a/1 | Reviewed | e87ac31..04a4f25, 6e9220c |
| 4 | `rizzdb-lsm` `version.rs`, `iter.rs`, `flush.rs`, `compact.rs`: levels, source order checks, point and merge iterators, flush writer with the memtable drop rule, compaction picking (base-level tombstone counting, push-down), trivial move, GC compaction, stepped merge bounded by entries read and written, output splitting | Tree-level and GC-termination proptests | 2, 3 | Reviewed | 269b1d1, be12169 |
| 5 | `LsmAuthority` (`rizzdb-txn/src/lsm.rs`): root, writer, `install` mutex (O(1) swaps, retired roots dropped outside), freeze (soft `max_frozen`), apply, reads (`get_by_key` on one root with the excluded-reader rule, `retained_values` capture order), retained log with coarsening, live bytes, durability methods (`AddL0Runs` on existing entries only, the creating `Replace(LsmEntry)` for entry-less tables with `ComponentEdit::apply` changed accordingly, `installed` building the `Version` with the uninstalled runs, entry-less tables with in-memory installs), open from an entry, replay with spills (no budget or age freezes), mixed databases, per-tree compaction state; `RowStorage`, `LsmConfig`, `LockClass::Lsm`; `new_authority`; `CreateTable` storage kind with `kind_version` 2 (`rizzdb-log` `codec.rs`, `record.rs`) | Authority-equivalence proptest (driving freeze, flush and compaction through the authority's test hooks); `get_by_key`, frozen-count and retained-cap tests; `ComponentEdit::apply` unit tests (`AddL0Runs` on a missing entry and `Replace(Lsm)` over an entry rejected; the creating `Replace` accepted; `AddL0Runs` skips runs the entry already names and keeps `live_bytes`/`next_sequence` at `ts <` the entry's `replay_from`); an entry-less table checkpointed, then reopened: `plan`'s entry checks pass; the dirty rule (`needs_write`, frozen, uninstalled; an empty entry-less table is dirty) and the **lost-run scenario** through the test hooks (entry-less T, capture C, in-memory flush R2 with `f2 > C`, `Replace` at C, checkpoint C2 with T otherwise clean returns `AddL0Runs { [R2], ts: C2 }`, reopen after WAL truncation reads R2's rows) | 1, 4 | Reviewed | 8c7c055, 3debe40 |
| 6 | Storage and checkpoint tasks (`storage.rs`), started only after the re-persist: steps, shared in-progress flush, checkpoint requests for entry-less tables, memtable run-merge installs, age and budget freezes, write stall (generation condvar) with bounded help and timeout, corrupt-table fast fail, `maintain_storage`; segment-size cap; `Durable::appended_bytes`; `CheckedVfs`; loom models 1–6 | Stall, help, age-rule, corrupt-tree, `CheckedVfs` and loom rows; **LSM-vs-reference engine differential on identical histories** (needs the storage tasks); **crash at every operation of a flush** (incl. a table without an entry, and its creating checkpoint) and of a replay spill with its re-persist (incl. a table created in the replayed tail); a run flushed in memory between a creating checkpoint's capture and its install is named by the next install (deterministic hook; reopen equals the model); the **lost-run scenario** end to end (entry-less T, capture C, in-memory flush R2 with `f2 > C`, `Replace` at C, a later checkpoint C2 with T otherwise clean, WAL truncated below C2, crash at every operation from C2's capture on → recovery reads R2's rows; must fail with C2's ticket clean); a **deterministic hook between `installed`'s `Version` build and its swap** that runs a step-0 in-memory flush of the same table on another thread: the flush waits for the manifest mutex, the final root holds R2 and `uninstalled = [R2]`, reads find its rows, the next install names it (must fail with the in-memory install outside the manifest mutex); **a failed checkpoint retires no installed run**: a table whose frozen memtable `write_checkpoint` flushed with its own install, then a later table's read fails → the run file survives the next cleanup and the table reads it; an entry-less table whose checkpoint flushes ran, then the checkpoint fails → its runs stay uninstalled and readable, the next checkpoint's `Replace` names them, and the directory holds exactly the referenced files after it; exit criteria 6, 7 | 5 | Reviewed | 2604807, 904b1f2 |
| 7 | Test campaign: model differential suites with `RowStorage::Lsm`, mixed databases, compaction crash-at-every-op scenarios, crash loop `--storage lsm` with `ShadowValidator::state_at` and install content checks, process-kill with LSM, read-error and work-bound tests, default switched to `RowStorage::Lsm` (tests pinned to the reference listed in the notes), the `RIZZDB_LSM_TINY=1` CI job, correctness run | Exit criteria 1, 3, 4, 6, 10 | 6 | Reviewed | fbe7f31..f9e8ca3, 096d184 |
| 8 | Measurements: `larger-than-memory` (heap, metadata ceiling, reopen), `lsm-reads`, latency run `--storage lsm` with the anatomy of item 2a, help-path tail, write and read amplification; `docs/archive/experiments/phase-13-results.md` | Exit criteria 5, 8, 9 | 7, 2a, 2b | Reviewed | 82769b9..a8f29d2, c572656 (docs), 9921ee8; review f1385e8, a4b28bf, 4a136c0, docs commit "Phase 13b items 2a, 2b and 8 reviewed" |
| 9 | Write amplification with checkpoints (P1 exit criterion 5; design "Write amplification with checkpoints"): rule A (`CheckpointTicket::keeps_wal`, `Frozen::freeze_wal`, `replay_wal`, `LsmEnv::wal`, `begin_checkpoint`/`write_checkpoint`/`installed`, the engine's carry-forward, `Engine::checkpoint_flushing`), rule B (`Picker::pick_with`, the authority's traffic flag); the harness's debt-inclusive figure (`Picker::level0`, `lsm_drain_level0`); `lsm-reads` and the post-load checkpoint (V4 memory run; the 4× run has none) flushing; tests adjusted where they relied on checkpoint flushes (asserting the flushes); re-measurement | The work item 9 rows of the test plan; existing suites, the crash loop `--storage lsm` (seeds 1–10, 20 iterations) and the `RIZZDB_LSM_TINY=1` job pass; exit criterion 11; item 8's latency run (60 s) and help tail without regression; results in the Phase 13 results | 8 | Reviewed | 72f8261..4d4da8b, 2a0787a (docs); review e0d561a..7113fd6, docs commit "Phase 13b item 9 reviewed" |

**Parallelism.** Items 2 and 3 touch disjoint files (2: `rizzdb-lsm` `key`/`hash`/`bloom`/`run`
and `rizzdb-log` `vfs.rs`/`sim.rs`; 3: `rizzdb-lsm` `cache`/`keylog` and `rizzdb-column`) and need
only 13a item 1, so they can run beside 13a items 2–6. Item 2a (anatomy) touches only the commit
guard (`rizzdb-txn` `lib.rs`, `locks.rs`) and the bench's latency run and needs no LSM code; it
runs first after 13a, so its finding (a `SimVfs` artifact or not) is known before the LSM
latency runs. Item 2b touches `sim.rs` after item 2. Item 1 touches `rizzdb-txn`, `rizzdb-core`
and the query crate's adapters, so it can run beside items 2–4 (not beside 2a: both touch
`lib.rs`). Items 5–8 are sequential.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

**Item 2** (decided by agent judgment (delegated 2026-11-02)):

1. **`Error::StorageCorrupted { file, offset, reason }` is added to `rizzdb-core` with item 2**
   (the run reader needs it); item 1 keeps the rest (`WriteStalled`, fallible reads). Every run
   check failure is `StorageCorrupted`, including 13a's `FileRef` checks (length, footer CRC,
   footer id: offset 0 or the footer's), as this spec's "Any failure" says; a missing file is the
   `Io` error of `Vfs::open_read` (recovery checks presence against its listing).
2. **`Vfs::open_read` has a default implementation** (a `Mutex` over `open`), so wrappers such as
   test `Vfs`s keep compiling; `StdVfs` opens the file read-only and shares it (`pread`),
   `SimVfs` returns a handle that counts as an operation (`open_read`) and keeps its file object
   alive like any handle. The contract test covers both implementations and the default, with
   four threads reading one handle. Reading after `remove` is not part of the contract.
3. **Retire hook instead of `RetireQueue`:** 13a item 3 (the queue) is implemented in parallel,
   so `RunHandle::on_drop(Retire)` takes `Retire = Arc<dyn Fn(FileId) + Send + Sync>`, called
   once with the run's id when the handle drops; item 5 passes a closure that pushes to the
   checkpointer's queue. Item 3 adds the cache eviction to the same `Drop`.
4. **API for items 4–5:** `RunWriter::new(vfs, id, tree, table, schema_columns, RunOptions {
   block_bytes, bloom_bits_per_key, origin })`, `push(key, ts, Option<&[u8]>)` (encoded values:
   `encode_row_value`, `encode_owner_value`), `entries`, `bytes` (output splitting),
   `blocks_written` (step accounting), `last_key`, `finish() -> RunRef`;
   `RunHandle::open(vfs, &RunRef, tree, table)`, `get(key, key_hash(key), at) ->
   Option<(Timestamp, Option<RunValue>)>` (the hash is passed so a lookup over many runs hashes
   once), `may_contain`, `read_block`, `props`, `metadata_bytes`; `RunCursor::seek(Arc<RunHandle>,
   Seek::{First, At(key, ts), AfterKey(key)})` with `entry()`/`advance()`. Decoded values are
   `RunValue::{Row(Row), Owner(u64)}`: a row-tree value must decode with `get_row` consuming it
   exactly, a key-tree value is exactly 8 bytes.
5. **Format details the tables leave open:** footer bytes 24..28 (between `filter_len` and
   `props_offset`) are reserved and must be 0; a block also ends at 1 024 entries
   (`MAX_BLOCK_ENTRIES`, the step bound); `max_shadow_ts` is the largest `ts` of an entry
   followed by an older entry of the same key (0 if none). The reader checks, beyond the CRCs:
   the meta layout (`index_offset ≥ 24`, the three blocks contiguous, ending at the footer),
   blocks contiguous from the header to the index, index last keys strictly ascending in entry
   order, entries strictly ordered within a block, each block's last entry equal to its index
   entry and its first entry after the previous block's last, `max_key` equal to the last index
   key, and the properties' internal rules (`shadowed = entries − distinct_keys`, ...).
6. **Writer misuse panics** (entries out of order or repeated `(key, ts)`, a row key that is not
   8 bytes, an owner that is not 8 bytes, `finish` without entries): these are caller bugs.
   A failed append or sync poisons the writer.
7. **XXH64 vectors:** the `xxhsum` self-test vectors (sanity buffer, seeds 0 and `PRIME32`) and
   further values of the C implementation; the implementation was also compared out of tree
   with `twox-hash` 2.1.5 for every length 0–299 and four seeds (identical).

**Item 1** (decided by agent judgment (delegated 2026-11-02)):

1. **Fallible reads:** `get`, `get_by_key`, `key_owner`, `scan_chunk`, `scan` and `latest`
   (provided), `scan_key_range` and `retained_values` return `Result`; `scan_in_chunks` and
   `Engine::latest_versions` propagate. `changed_after`/`key_changed_after` stay infallible
   (debug cross-check only; the cross-check treats a read error as "cannot answer").
2. **Callers:** `Txn` reads and the write checks (`insert`'s `key_owner`, `update`/`delete`'s
   read) return the error after the read guard's leave check (`guarded`, `check_live` before
   the checked result), so an excluded pin reports `SnapshotTooOld` first and nothing is
   buffered. Index paths (`committed_matches`, rechecks, `fetch_from_store`, facets, the scan
   fallbacks) and the projection scan fallback propagate. `SyncBuild::build` returns
   `Result`: an error is a failed attempt exactly like a panic (`build_failures`, backoff,
   `max_rebuilds`). A projection compaction whose build fails is abandoned, stays requested and
   **backs off** (new `ProjectionStats::failed_builds`; review of item 1): the `k`-th consecutive
   failure delays the next attempt by `rebuild_backoff × 2^(k−1)` (clock seam, no terminal
   state: compaction is optional and the projection answers from its delta), and the task step
   reports no progress while it backs off, so a permanent read error never makes the executor
   loop on `Step::Progress`. An index prune pass ends at a keep-set read error
   (new `IndexStats::prune_read_errors`; the next pass reselects the batch). The checkpoint
   source and `write_full_state` propagate (the checkpoint fails, its files are retired).
   Recovery's `RowLookup::Error` is `rizzdb_core::Error`: a validation read error fails
   `Engine::open` with it whatever the invalid-record policy (13a's outer error). The query
   crate reads only through `Txn`, whose methods already returned `Result`: no change there.
3. **`Txn::prepare` returns `Result`**: the liveness check (`enter`: excluded or past the
   read-write age limit → `SnapshotTooOld`), a new `Authority::admit_write()` (default `Ok`) for
   every written table, the liveness check again (review of item 1: an admission may wait, item
   6's stall; the commit section checks once more), then the record; `commit` returns its error before
   the commit mutex is taken (no timestamp, nothing written, nothing poisoned; the
   transaction's writes are discarded with it and the caller retries with a new transaction,
   as after `WriteConflict`). Item 6 implements the corrupt-tree fast fail in the LSM
   authority's `admit_write` and adds the stall wait and help step to `prepare` beside it.
4. **`Error::WriteStalled { table, reason }`** is added (unused until item 6).
5. **Test authority:** `testing::ReadFaults` (`EngineConfig::read_faults`, doc-hidden) wraps the
   named table's authority at creation and at recovery; armed, it fails every read with
   `StorageCorrupted` (and `write_checkpoint`, after allocating an id) and `admit_write` with
   `Io`, with optional hooks inside the failing read and inside every admission check. Tests:
   `tests/read_errors.rs` (Txn reads and writes, the excluded reader for reads, insert, update
   and delete, liveness around the admission, admission, builds, the projection compaction's
   backoff, index rechecks and row-store fetches, checkpoint failures with the attempt's files
   deleted by the next cleanup, also after another table's file was written, recovery) and
   `index::tests::a_read_error_ends_an_index_prune_pass`. GC passes read no reference or
   columnar authority, so with faults armed `gc()` runs (asserted); the LSM's flush and
   compaction reads come with items 4–6.

**Item 3** (decided by agent judgment (delegated 2026-11-02)):

1. **Delta-log additions** (`DeltaRoot`): `newest_at(seq, at)`, `versions_of(seq)` and
   `cursor(after) -> DeltaCursor` (an iterator of `(seq, ts, Option<u32>)`) see the entries with
   `t0 < ts`, like `fetch` and `merge_scan` (`t0 = 0` for the memtable's empty segment). An
   absent row costs one row-set test; `newest_at` passes the tail once and binary-searches each
   run. The cursor gathers one row at a time from every run and a sorted copy of the tail, so
   its order within a row is ts descending without a heap. `values(entry)` returns every column
   of a put. `heap_bytes()` is an O(1)-in-entries estimate from slot sizes (chunks, arena slots
   plus the string and JSON bytes the writer now counts, run and tail entries, row set, shadow
   prefix; 32 B per overflow string for the writer's interning map); a unit test bounds it
   against the payload.
2. **`SetOnce`, `Arena` and `ArenaWriter` are public** (`ArenaWriter::new/push/arena/len`,
   `Arena::get/chunks/chunk_entries`); `SetOnce` gained `Default`.
3. **A commit can hold a tombstone and a put of one key at one timestamp** (a transaction
   deletes the row owning a key and inserts another row with it; the spec's apply appends both
   at `ts`, in `RowId` order). The key log resolves the pair to the put (the key's state after
   the commit): seals and merges keep one entry per `(key, ts)`, and `newest_at` and the cursor
   resolve pairs that a seal split across sources. So a flush never pushes two entries at one
   `(key, ts)`, which the run writer forbids. Item 5's apply needs no special order.
4. **Key log layout:** entries live in one `Arena<(Arc<[u8]>, ts, owner | TOMBSTONE)>` in log
   order; sealed runs hold sorted copies of their entries (the keys' `Arc`s shared), merged with
   the delta log's `RunMergePolicy`; one key log per memtable, so it has no generation.
   `KeyLogWriter::{new(chunk_entries, tail_bound), append(key, ts, Option<owner>), root,
   install_merged_run, seal_stats}`; `KeyLogRoot::{newest_at, cursor(Bound<&[u8]>), merge_runs,
   heap_bytes, len, tail_len, run_tiers}`.
5. **Block cache:** `BlockCache::new(capacity)` (16 shards; `with_shards` for tests), shard by
   XXH64 of `(file id, offset)`; a block whose charge exceeds a shard's capacity is not cached;
   replacing a cached block is not an eviction; evicted and replaced blocks are dropped after the
   shard lock is released. `RunHandle::with_cache(cache)` routes `get` and cursors through
   `RunHandle::block(i)` (`read_block` bypasses the cache); the handle's `Drop` evicts its blocks
   by the index's offsets, one shard hold per block. The ±50 % charge check
   (`tests/block_charge.rs`) uses `stats_alloc` as a dev-dependency (already in the workspace
   through `rizzdb-bench`, no new crate): decoded/charge = 1.32 for five-column rows, 0.67 for
   integer keys. (Review of items 2–3: the charge is now the decoded heap bytes computed at
   decode; decoded/charge = 0.98–1.00 for five-column, wide all-NULL, bool and short-text rows
   and for integer and text keys.)
6. **Loom:** the spec names no key-log model; `loom_key_log_publishes_whole_commits` (a commit
   with a delete-insert pair across an arena chunk and a seal, published through a mutex, is
   seen whole) is added and runs with `cargo test -p rizzdb-lsm --release --lib loom` under
   `--cfg loom`.

**Item 4** (decided by agent judgment (delegated 2026-11-02)):

1. **API for item 5.** `version`: `Levels` (one tree: `empty`, `new(tree, table, Vec<Vec<Arc<RunHandle>>>)`,
   `from_tree(tree, table, &LsmTree, resolve)` where `resolve` returns an existing handle of the
   current version (`find(id)`) or opens one, `to_tree`, `level(l)`, `runs`, `find`,
   `level_bytes`, `max_ts`, `entries`, `metadata_bytes`, `get(key, hash, at)`, `versions(key,
   hash)`, `verify_source_order` (reads every block; tests)); `Version` (`empty(table)`,
   `new(rows, keys)`, `tree`, `rows`, `keys`, `with_tree`, `find`, `metadata_bytes`); `LevelEdit
   { removed: [(level, FileId)], level, added: [RunRef] }` with `is_current(&LsmTree)` (the stale
   check) and `apply(&LsmTree) -> LsmTree`. 13a's `ComponentEdit` has no compaction variant: item
   5 applies a `LevelEdit` to the table's LSM entry under the manifest mutex (a new edit variant
   or a direct entry rewrite is item 5's call). `iter`: `Mem::{Rows(&DeltaRoot), Keys(&KeyLogRoot)}`
   (`newest_at`, `versions`, `cursor`), `point_read(mems, levels, key, at)`, `versions(mems,
   levels, key)`, `MergeCursor::new(mems, levels, Bound)` with `next_key(at) -> KeyVersion { key,
   version }` (one key per call: `scan_chunk`'s keys visited) and `entry`/`advance`;
   `MergeCursor::over_runs` and `LevelCursor` for compactions. Values are `RunValue` from every
   source (a row memtable entry becomes `Row::new(values(e))`). `flush`: `FlushJob::new(table,
   schema_columns, &DeltaRoot, &KeyLogRoot, freeze_ts, version_horizon, RunOptions)` (`H =
   min(version_horizon, freeze_ts)`; `origin` Flush or Spill), `step(vfs, allocate) ->
   StepWork`, `is_done`, `files` (every file created, to retire on failure), `finish() ->
   FlushOutput { rows, keys: Option<RunRef>, stats }`. `compact`: `CompactionConfig` (`l0_trigger`,
   `level_base_bytes`, `level_ratio`, `run_target_bytes`, `block_bytes`, `bloom_bits_per_key`),
   `Picker::pick(&Levels, H, &config) -> Option<CompactionPlan>` (the picker holds the
   round-robin cursors: one per tree in `LsmShared`), `Compaction::new(plan, &config)`,
   `step`, `is_done`, `files`, `finish() -> CompactionOutput { edit, stats }`; `score`,
   `at_base`, `droppable` are public for statistics and tests. A step after an error returns an
   error (the job is failed; the caller retires `files()`).
2. **Level 0 is strictly ordered by timestamps:** `min_ts` of each L0 run is above `max_ts` of
   the next (older) one, stronger than 13a's non-increasing `max_ts`; flushes and spills cover
   consecutive freeze intervals and a GC rewrite keeps its place, so it always holds. `Levels::new`
   rejects a violation (and overlapping runs in a level ≥ 1, a run of another tree or table, a run
   named twice) with `StorageCorrupted` naming the run.
3. **GC rewrites** have exactly one output (none if everything drops) that takes its input's
   place, also in level 0; for a level-0 rewrite the base-level check includes the older L0 runs.
   The **push-down of an L0 run** is the L0 compaction (every L0 run), so an L0 compaction still
   takes every L0 run.
4. **GC counting** (the props have no per-timestamp tombstone count): shadowed entries count if
   `max_shadow_ts ≤ H`, tombstones if the run is at its base level and its `max_ts ≤ H`; the two
   sets overlap (a shadowed tombstone), so `droppable = max(both)`, a lower bound of what the
   rewrite drops; a candidate needs `droppable > 0` and `droppable ≥ entries / 4` (without the `>
   0`, runs of fewer than four entries would be rewritten forever). Termination: `Σ (LEVELS −
   level)` over all entries strictly decreases with every compaction (module documentation of
   `compact.rs`). The termination proptest asserts that no GC or push-down candidate is left
   (tombstones below the quarter threshold stay until a merge passes them).
5. **Base level by key range only** (the spec's rule), at pick time for counting and per key in
   the merge, over the runs older than the output fixed at pick time (one compaction per tree).
6. **Scores** use the runs' file lengths; the round-robin cursor of a level is the picked run's
   `min_key`. Compaction outputs record the largest `schema_columns` of their inputs (rows keep
   their own slot counts, ADR-0020). A trivial move's edit re-adds the same `RunRef` (the handle
   is reused by `from_tree`).
7. **Step accounting:** a step reads at most 1 024 entries (dropped ones included) and writes at
   most one block; finishing a run (its last block and meta region) counts as the step's block,
   and an output split happens at a key boundary before the next key's first entry is read.
   `MergeCursor` takes a linear minimum over its sources (at most a few dozen).
8. **Tests** (`crates/rizzdb-lsm/tests/tree.rs`): the tree-level proptest (both trees, random
   commits including put/tombstone mixes and increasing-key appends, freezes, stepped flushes
   and compactions, horizons; after every install the full source order invariant; at every
   check point reads and three scans at up to eight `T ∈ [H, now]` against the model; the
   physical entries are a subset of the model with every entry `> H` and every newest `≤ H`
   present unless a dropped tombstone; each finished flush and compaction equals the drop rule
   applied to its inputs with the test's own base check), the GC-termination proptest, and
   deterministic tests for trivial moves, tombstone push-down and base-level drops, a level-0 GC
   rewrite over an older L0 run, step bounds over 3 000 versions of one key, output splitting,
   shape and stale-edit rejection, scores and round robin, and a seeded run asserting that every
   compaction kind occurs.
9. **Review fixes** (be12169). Trivial moves take several pairwise key-disjoint inputs (the
   L0 compaction of insert-only flushes) and push-downs without overlap below even with
   garbage (`CompactionKind::TrivialMove`; the plan's `inputs` are the moved runs, the edit
   adds them by key). `Levels` keeps a run-id index (`find` O(1)), `overlapping` and the new
   `overlaps` binary-search levels ≥ 1. `LevelEdit` gained `deep`, the
   `deep_fingerprint` (XXH64 of the `(level, id)` pairs of levels ≥ 1) of the tree it was
   picked on; `is_current` also requires it unchanged. A content fingerprint rather than a
   generation counter: the crate is pure and the manifest has no counter, run ids are never
   reused, and with one compaction per tree only level-0 additions happen between pick and
   install. A deep-tree proptest (L1 target 256 bytes, 48 random keys, 160 checked, up to 360
   operations) reaches depth ≥ 3 in ~90% of its cases.

**Item 5** (decided by agent judgment (delegated 2026-11-02)):

1. **Compaction edit:** a new `ComponentEdit::ApplyLevelEdit { tree, removed, level, added }` in
   `rizzdb-log` (pure entry logic); `rizzdb-lsm`'s `LevelEdit::is_current`, with its deep
   fingerprint, is checked first under the same manifest mutex.
2. **The storage kind is a `TableDef` field** (`TableDef::storage`); catalog `kind_version` 2 is
   written only for LSM tables, so databases without LSM tables stay byte-identical to 13a.
3. **The drop-rule and excluded-reader horizon** is the authority's coverage lower bound (raised
   by `prune` after `horizons()` excluded older pins; never above the engine's version horizon),
   so the authority holds no handle on the engine atomic.
4. **Before recovery's re-persist** (`start_storage`) every flush installs in memory; the
   re-persist names the spills and its own flushes in one edit.
5. **Pre-replay lease spill unit** = `memtable_bytes / 4`; a spill the lease cannot cover is
   skipped and counted (`LsmStatus::spills_skipped`).
6. **Equivalence proptest** compares `scan_chunk` by concatenated chunks of `max` 1–5 (chunk
   boundaries depend on physical keys) and `retained_values` after both authorities pruned to
   their horizon.
7. **`RowStorage` defaults to `Reference` until item 7**; test hooks (doc-hidden): `lsm_freeze`,
   `lsm_flush`, `lsm_compact`, `lsm_status`, `lsm_run_ids`, `set_lsm_install_hook`.
8. **Review fixes** (agent code review of item 5). The retained log's coarsening sweeps the
   whole log in windows of `2 × max` entries, removing the smallest-delta entries (never two
   adjacent ones nor the newest) instead of always merging the front pair, and `prune` reports
   `more` while it runs, so a GC pass ends with at most `RETAINED_CAP` entries under a stuck
   horizon. `ComponentEdit::apply` checks the shape `rizzdb_lsm::Levels` builds (level 0
   strictly ordered by timestamps, no run named twice) before an install; an `AddL0Runs`
   below the entry's `replay_from` drops its runs at or below it as covered (a flush install
   named them, a compaction may have removed them since). Replay checks the id lease before
   every spill flush. LSM root cells are ranked `ROOT` (9), the `install` mutex alone `LSM`
   (8). New test hook `set_lsm_flush_hook` (after a flush's job, before its install).

**Item 6** (decided by agent judgment (delegated 2026-11-02)):

1. **Storage module** (`rizzdb-txn/src/storage.rs`): `StorageProgress` (generation + condvar,
   bumped by every flush, compaction and freeze install and by a corrupt-tree discovery),
   `LsmStats` (`EngineInner::lsm_stats`: flushes, compactions, run merges, age and budget
   freezes, checkpoint requests and task checkpoints, stalls, timeouts, stall and help time
   with histograms, `section_io`), `EngineInner::{maintain_storage, maintain_storage_for}`.
   A storage step is the spec's order (flush step, memtable run merge, age rule, then the
   budget rule, then a compaction step of the row tree, else the key tree). Task steps
   `try_lock` the `flush` and compaction mutexes (another holder continues the same shared
   job) and respect the backoff (`rebuild_backoff × 2^(k−1)` after `k` consecutive failures,
   clock seam, for flushes and for compactions that failed with anything but
   `StorageCorrupted`); a helper waits for the mutex and ignores the backoff (its error goes
   to the committer).
2. **The `l0_stop` stall counts only trees a compaction can reduce** (a table with an entry
   and no uninstalled runs). An entry-less table accumulates uninstalled level-0 runs until a
   checkpoint names them; the storage step requests one at `l0_trigger` uninstalled runs (the
   checkpoint task, or `maintain()` / `maintain_storage()` without an executor), never a help
   call. Without an executor and without checkpoints each in-memory flush rebuilds the
   `Version` in O(runs), so the help tail grows with the uninstalled runs (measured: about
   8 ms per help at 2 000 runs of 1 KiB memtables); item 8 reports the help-path tail.
3. **Help** (no executor): frozen rule → one flush of the table; level-0 rule → steps of one
   compaction of that tree until it is below `l0_stop` or the compaction finished; budget rule
   → the table with the most memtable bytes: a freeze if it has nothing frozen, then one
   flush. Corrupt tables are skipped by the budget rules (stall and freeze).
4. **The age rule's clock**: the writer records a clock reading (`first_at`) once per
   memtable, at its first apply; `MemRoot::first_at` carries it to the storage step.
5. **The checkpoint task is spawned with the first LSM table** (`TaskId` order: checkpoint,
   then the table's storage task); `maintain()` steps storage and checkpoint only when LSM
   tables exist, so reference-only databases keep 13a's caller-driven checkpoints and their
   task counts. WAL volume: `WalWriter`/`Durable::appended_bytes` (encoded frames, a shared
   atomic `appended_counter`), the mark taken at each checkpoint capture.
6. **`Clock::on_advance(Weak<dyn Fn>)`** (default no-op): `SimClock::advance`/`set` call
   the registered hooks; the engine's hook bumps `StorageProgress`. Stall time is measured on
   the clock seam.
7. **`CheckedVfs`** (`checked_vfs.rs`) wraps the engine's `Vfs` at create and open, and every
   file and read handle it returns; allowed in the commit section: files named `wal-*`,
   `sync_dir` (the rollover's) and `random_u64`.
8. **Segment cap**: `LsmConfig::segment_cap() = max(1 MiB, memory_budget / 16)`, applied at
   create with `RowStorage::Lsm` and at recovery when LSM tables exist or are configured;
   `EngineInner::wal_segment_size()` reports the size in use.
9. **Loom**: the root publication protocol is a generic `lsm::publish::Publisher` shared by
   `LsmAuthority` and models 1–4 and 6 (abstract sources); model 5 drives the real
   `StorageProgress`. Each model has a `should_panic` twin with the named protocol break
   (two swaps; a root loaded before `install`; no leave check; `Drop` deleting directly, in
   a trivial move whose installer opened a second handle of the moved run; the root loaded
   before `applied`; a waiter without the generation, which reports the lost wake-up through
   the generation as oracle since loom cannot unwind from the deadlock), so the must-fail
   checks run with every loom pass.
10. **Hooks** (doc-hidden): `lsm_freeze`, `lsm_flush`, `lsm_compact` stay; tests drive the
    storage through `maintain()`, `maintain_storage()` and a manual executor.

**Item 7** (decided by agent judgment (delegated 2026-11-02)):

1. **Default switched:** `RowStorage::Lsm` is the default for new tables. `LsmConfig::standard()`
   holds the spec's defaults, `LsmConfig::tiny()` the tiny settings (memtable 4 KiB, run target
   16 KiB, L0 trigger 2, plus 1 KiB blocks and a 64 KiB L1 so deeper levels occur), and
   `LsmConfig::default()` is `tiny()` when `RIZZDB_LSM_TINY=1` (read once per process,
   `rizzdb_txn::lsm_tiny`; **debug builds only** since the agent code review of item 7, so a
   release measurement never runs tiny by accident). Tests whose seeds or sizes are tuned to the
   standard settings use `standard()` explicitly (the crash loop's config, the configuration
   test). The bench (`rizzdb-bench` `engine_config`, `commit-disk`) uses
   `rizzdb_bench::workload::bench_lsm()`: `LsmConfig::standard()` unless `rizzdb-experiment --lsm
   tiny` asks otherwise; every run prints the settings (`lsm config: …`).
2. **Tests pinned to `RowStorage::Reference`** (they assert the reference authority's physical
   effects or 13a's full-state component, not behavior): `carry_forward.rs` and `checkpoint.rs`
   (whole files: full-state files, entries, chunked checkpoint reads, `manifest_state`);
   `engine.rs` `gc_without_pins_keeps_one_version_per_live_row`,
   `pinned_snapshots_survive_gc_and_later_commits`, `open_transaction_pins_the_horizon`,
   `gc_steps_respect_work_batch`, `chunked_reads_respect_work_batch` (version counts, GC and
   chunk holds); `horizons.rs` `gc_excludes_expired_read_write_pins`,
   `read_only_guarantee_then_revocation_over_budget`, `gc_of_a_hot_row_is_bounded_per_hold`,
   `long_read_only_snapshot_does_not_hold_the_conflict_table` (versions reclaimed);
   `maintenance.rs` `each_representation_has_its_own_task`,
   `reopen_spawns_a_task_per_existing_representation` (task counts: LSM tables add storage and
   checkpoint tasks); `recovery_v2.rs` `a_lease_extending_checkpoint_crashed_at_every_operation`
   (manifest counts: an LSM configuration sizes the pre-replay lease for spills) and
   `replay_leaves_no_superseded_versions`; `read_errors.rs`
   `a_checkpoint_failing_after_another_tables_file_retires_it` (the attempt's `.tbl` file; an
   LSM flush output survives a failed checkpoint by design); the `lib.rs` unit tests
   `open_authority_checks_the_component`, `dirty_tracking_follows_mutations_and_installs`,
   `the_install_assertion_rejects_entries_without_a_written_file` (full-state entries); and
   `projection::tests::swaps_install_under_saturation` (commit-mutex saturation: under tiny LSM
   settings the writers wait in the write stall instead). The model differential suites assert
   the reference's physical GC effects in separate reference runs
   (`reference_engine_matches_model_on_2k_histories`, `reference_historical_reads_match_model`).
   `index_differential.rs` `crashes_around_index_ddl_and_checkpoints` halts in `0..60` operations
   (was `0..40`): an LSM checkpoint does more operations, so fewer halts landed after it.
   Agent code review of item 7: `horizons.rs` `gc_excludes_expired_read_write_pins` and
   `read_only_guarantee_then_revocation_over_budget` also run on LSM (`…_with_lsm`; only the
   `version_count` assertions are gated on the reference, the retained bytes match), and
   `checkpoint.rs` has an LSM counterpart of the crash at every operation of the checkpoint/WAL
   interleaving (`…_with_lsm`: 1 KiB memtables, so the interleaved checkpoints flush; `max_frozen`
   and `l0_stop` out of reach because the scenario's commits run inside the checkpoint's own file
   operations, where a help would wait for the checkpointing thread's own locks; content checked
   per LSM entry at its replay point).
3. **Model differential suites with LSM** (exit criterion 1): `differential.rs` and the query
   crate's `differential.rs` run on `RowStorage::Lsm` with `LsmConfig::tiny()`; `EngineTarget`
   runs `maintain_storage()` after a deterministic 10 % of commits. The 10k suites assert that
   storage work ran in aggregate (at least as many flushes as histories and a compaction per four
   histories; agent code review of item 7: not one flush in **every** history — short histories
   may not fill a memtable: 94 of 10 000 had none, and at most 2 % are allowed). The model's history
   executor now returns a read's error as the operation's result (`OpResult::Failed`) instead of
   unwrapping it: after a crash halt an LSM read of a run fails with `Io` (the reference
   authority read memory), which only crash histories meet.
4. **Crash loop `--storage lsm`** (`rizzdb-experiment crash --storage lsm|reference`, default
   reference): tiny settings (memtable 4 KiB, run target 16 KiB, L0 trigger 2), `maintain()` and
   `maintain_storage()` steps between commits (so commits and GC land between flush and
   compaction steps; the checkpoint hook still commits between a checkpoint's tables), stall
   timeout 1 s (after a halt every help step fails and is waited out), a halt budget of
   `20..20 000` operations (LSM commits do about ten times the operations). **Install content
   check:** after every driver step that installed a manifest (flushes, compactions, lease
   extensions, checkpoints) and at every re-persist, the newest durable manifest of a crash copy is
   read with `rizzdb_txn::testing::manifest_contents` (full-state files; an LSM entry's runs alone,
   without memtable or WAL, at its `replay_from`, checking also that no run holds an entry above
   it and that the key tree maps exactly the visible rows' keys) and each table equals
   `ShadowValidator::state_at(replay_from)` (the validator keeps per-row version chains from its
   attach point, `attach_with_history`); checkpoints also compare catalog and counters. Reads that
   fail with `Io` after the halt end the iteration like a failed commit; an `Io` (or `Poisoned`, or
   a failed checkpoint) before the halt, or any other error, fails the run (agent code review of
   item 7: a lost or deleted run file must not pass as the halt). `installs checked` counts only
   checks that compared at least one table (`installs_not_compared` the others); the headline
   metric is `lsm_components_checked` (LSM entries read from their runs and compared, at installs,
   checkpoints and re-persists). CI runs 8 iterations of
   seed 10 (`crash_loop_recovers_every_time_with_lsm`).
5. **Process kill with LSM** (`process_kill_keeps_acknowledged_commits_with_lsm`): the child
   runs tiny LSM settings with a `ThreadExecutor` (storage and checkpoint tasks beside the
   commits); the parent asserts that a child's durable manifest, read before the reopen (whose
   replay spills add the parent's own runs), names row runs (agent code review of item 7).
6. **Campaign tests** (`tests/lsm_campaign.rs`): crash at every operation of a merge compaction,
   a trivial move, a GC rewrite, a checkpoint with two frozen memtables beside a clean table, a
   compaction whose first output allocation extends the id lease (new doc-hidden hook
   `EngineInner::use_up_file_id_lease`, `Checkpointer::lease_remaining`), and a checkpoint of a
   mixed database writing a full-state file and an LSM flush; each recovers the fixture's rows and
   a second recovery leaves exactly the referenced files. The model differential suite on a mixed
   database (a reference engine's full-state table, the history's table an LSM table) equals the
   model and a reference engine on the same base. A run block corrupted on disk fails the reads
   of its rows with `StorageCorrupted` naming the file (not poisoned), the other table answers,
   the compaction stops (`corrupt_trees`) and an index build fails (`build_failures`) without
   attaching. The re-persist gate's crash test is `a_spilling_recovery_crashed_at_every_operation`
   (item 6, every operation of `Engine::open`) with the storage-step assertion; a P0 database
   opened with `RowStorage::Lsm` and new LSM tables beside the upgraded ones is
   `recovery_v2.rs` `p0_database_upgrades_and_mixes_with_new_tables` (its new tables are LSM
   tables now). The work-bound row is item 6's `lsm_holds_are_bounded` (with and without the
   block cache).
7. **CI:** a job `lsm-tiny` runs `cargo nextest run --workspace` with `RIZZDB_LSM_TINY=1`, and the
   definition of done in `AGENTS.md` lists it.

8. **Results** (2026-11-03; `SimVfs`; release builds of `f9e8ca3`, the crash loops at
   `f9e8ca31e8fdf84a1180636a1511b9c4a8e7428e`). Crash loops, seeds 1–10, 20 iterations each, 20 000
   rows: `rizzdb-experiment crash --storage lsm|reference --iterations 20 --seed <s>`. Every run
   recovered 20/20, with every content check equal (columns: recoveries at `A` / at `A + 1`,
   acknowledged commits, checkpoints before a halt, re-persists, installs whose durable content
   was checked, LSM components compared with `state_at`, flushes / compactions):

   | storage | seed | recovered | `A` / `A + 1` | commits | checkpoints | re-persists | installs checked | LSM components | flushes / compactions |
   | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
   | lsm | 1 | 20/20 | 20 / 0 | 630 | 1 | 15 | 478 | 477 | 504 / 85 |
   | lsm | 2 | 20/20 | 20 / 0 | 1171 | 2 | 19 | 881 | 879 | 925 / 167 |
   | lsm | 3 | 20/20 | 20 / 0 | 925 | 1 | 18 | 667 | 666 | 705 / 124 |
   | lsm | 4 | 20/20 | 20 / 0 | 926 | 2 | 18 | 673 | 671 | 708 / 127 |
   | lsm | 5 | 20/20 | 20 / 0 | 948 | 2 | 19 | 712 | 710 | 752 / 140 |
   | lsm | 6 | 20/20 | 20 / 0 | 1052 | 4 | 19 | 774 | 770 | 809 / 139 |
   | lsm | 7 | 20/20 | 20 / 0 | 1050 | 1 | 19 | 775 | 774 | 806 / 139 |
   | lsm | 8 | 20/20 | 20 / 0 | 1108 | 4 | 20 | 815 | 811 | 862 / 161 |
   | lsm | 9 | 20/20 | 20 / 0 | 1235 | 5 | 18 | 919 | 914 | 965 / 171 |
   | lsm | 10 | 20/20 | 20 / 0 | 855 | 5 | 17 | 612 | 607 | 648 / 118 |
   | reference | 1 | 20/20 | 20 / 0 | 9622 | 16 | 20 | 17 | 0 | 0 / 0 |
   | reference | 2 | 20/20 | 20 / 0 | 8266 | 22 | 20 | 23 | 0 | 0 / 0 |
   | reference | 3 | 20/20 | 20 / 0 | 10064 | 31 | 20 | 32 | 0 | 0 / 0 |
   | reference | 4 | 20/20 | 19 / 1 | 10593 | 30 | 20 | 31 | 0 | 0 / 0 |
   | reference | 5 | 20/20 | 17 / 3 | 8977 | 19 | 20 | 20 | 0 | 0 / 0 |
   | reference | 6 | 20/20 | 19 / 1 | 9767 | 15 | 20 | 16 | 0 | 0 / 0 |
   | reference | 7 | 20/20 | 20 / 0 | 9769 | 24 | 20 | 25 | 0 | 0 / 0 |
   | reference | 8 | 20/20 | 18 / 2 | 6997 | 11 | 20 | 12 | 0 | 0 / 0 |
   | reference | 9 | 20/20 | 18 / 2 | 7116 | 16 | 20 | 17 | 0 | 0 / 0 |
   | reference | 10 | 20/20 | 20 / 0 | 8594 | 16 | 20 | 17 | 0 | 0 / 0 |

   The LSM runs take 34–52 s each (about 20 s of it the 1 s stall timeouts after halts); none
   reached `A + 1` at this scale (a halt rarely lands in the WAL append among the flush and
   compaction operations); the CI test (`crash_loop_recovers_every_time_with_lsm`, 5 000 rows,
   8 iterations, seed 10) does: 7 at `A`, 1 at `A + 1`. Process kill with LSM
   (`cargo nextest run -p rizzdb-txn --test process_kill
   process_kill_keeps_acknowledged_commits_with_lsm`, three runs at `f9e8ca3`, random seeds
   2016139139569477977, 2527814409160893086, 7357304002572288515): 20/20 each, 1.9–2.2 s, the
   reopened table holding 4–5 row runs. Correctness run (exit criterion 10, LSM tables by default,
   standard settings, thread executor): `rizzdb-experiment correctness --seconds 600` (1 M rows,
   commit rate 2 000/s) on the item-7 tree before `fbe7f31` (same engine code; only test hooks
   were added after): 1 181 766 commits, 1 624 shadow-oracle observations, **0 divergences**, 18
   checkpoints, no maintenance panic. Full definition of done and `RIZZDB_LSM_TINY=1 cargo nextest
   run --workspace` at `f9e8ca3`: 640/640 each. Items 6–7 found **no engine bug**; the fixes in
   this item are test harness and test-tuning changes (listed above, and `ae09c72`: the crash
   loop accepted `WriteStalled` from an interleaved commit only after the halt; `f9e8ca3`: an index
   test settles LSM storage before asserting an idle `maintain()`).
9. **Re-runs after the agent code review of item 7** (2026-11-03; release builds of
   `096d1848091a02a7248d2ab733c75892a9260a1b`, the final code: only this documentation commit
   follows; `SimVfs`). Crash loops
   `rizzdb-experiment crash --storage lsm --iterations 20 --seed <s>`, seeds 1–10, 20 000 rows,
   with M1's halt-only error acceptance: every seed recovered 20/20 (all at `A`), every content
   check equal, no install check that compared nothing (`installs_not_compared` 0), 32–50 s each (the
   `lsm config` line these runs print is the bench default; the crash loop uses its own tiny
   `crash_config`).
   The runs are deterministic: commits, checkpoints, re-persists, installs checked and flushes /
   compactions equal the table in note 8; the LSM components compared now also count
   checkpoints and re-persists:

   | seed | recovered | commits | installs checked | LSM components | flushes / compactions |
   | --- | --- | --- | --- | --- | --- |
   | 1 | 20/20 | 630 | 478 | 493 | 504 / 85 |
   | 2 | 20/20 | 1171 | 881 | 900 | 925 / 167 |
   | 3 | 20/20 | 925 | 667 | 685 | 705 / 124 |
   | 4 | 20/20 | 926 | 673 | 691 | 708 / 127 |
   | 5 | 20/20 | 948 | 712 | 731 | 752 / 140 |
   | 6 | 20/20 | 1052 | 774 | 793 | 809 / 139 |
   | 7 | 20/20 | 1050 | 775 | 794 | 806 / 139 |
   | 8 | 20/20 | 1108 | 815 | 835 | 862 / 161 |
   | 9 | 20/20 | 1235 | 919 | 937 | 965 / 171 |
   | 10 | 20/20 | 855 | 612 | 629 | 648 / 118 |

   Correctness run (exit criterion 10; LSM tables by default, `lsm config` printed: the standard
   settings; thread executor; run beside the crash loops on a 10-core machine):
   `rizzdb-experiment correctness --seconds 600` (1 M rows, commit rate 2 000/s): 1 166 595
   commits, 1 719 shadow-oracle observations, **0 divergences**, 17 checkpoints, no maintenance
   panic. Definition of done incl. `RIZZDB_LSM_TINY=1 cargo nextest run --workspace` at `096d184`:
   649/649 each. The review's fixes changed engine behavior only in the help path (backoff,
   try-locked helper checkpoint), the dead checkpoint task and the retained log's coarsening;
   none of the review's findings was a correctness bug in recovery or reads.

**Items 2a and 2b** (decided by agent judgment (delegated 2026-11-02); results in
[Phase 13 results](../experiments/phase-13-results.md)):

1. **Anatomy** (`rizzdb-txn` `anatomy.rs`, the commit guard): recorded only with lock statistics
   on (a `Recorder` in the guard; one branch per mark otherwise). Phases: `validate`,
   `wal_append`, `wal_sync`, `record` (recent-change table, split from the spec's "publication"),
   `authority`, `sync_apply`, `subscription`, `publication`; each hold also carries its kind
   (`Commit`, `Ddl`, `Maintenance`, `Checkpoint` capture, `Other`), because the longest hold of
   a window need not be a transaction's. The WAL keeps its last sync duration and rollover
   (`WalWriter::last_write`, `Durable::wal_last_write`), so the split needs no extra clock
   read. `Engine::take_anatomy_window` (doc-hidden measurement API) returns and resets the
   window: its longest hold, each phase's and each kind's maximum. Overhead: none measurable
   with lock statistics off or on (saturated pairs, results).
2. **`SimVfs::measure_holds`/`take_holds`** (measurement only): times every hold of the
   simulated file system's mutex from its acquisition and names the longest (operation, file,
   length), and the longest wait for it (review finding H1: the first version started the
   clock before the acquisition, so a waiter's wait counted as its hold). Without it the
   anatomy could say "the WAL append" but not why.
3. **Latency run options:** `--storage lsm|reference` (default reference, the Phase 10/11
   harness) and `--segment-size`; every run prints `storage`, `segment_size` and the anatomy
   (the ten longest windows, one line each, plus per-phase and per-kind maxima).
4. **Verdict** (results, item 2a; re-measured after review finding H1, which found waits
   counted as holds): the maxima are transaction commits whose WAL append **waited** for the
   `SimVfs` mutex at every checkpoint (every 10 s) while the checkpoint's `sync` of its 65 MB
   `.tbl` copied into the durable `Vec` under it (7.5–28.5 ms; the append's own holds stay
   ≤ 4.3 ms and never in a checkpoint window). The stated hypothesis (the WAL segment's own
   reallocation) is **rejected**: 1 MiB segments leave the maxima in place. Item 2b ran anyway,
   because the cause is `SimVfs` code (exit criterion 8) and paging removes it; re-measured,
   no checkpoint window holds a commit waiting for a `.tbl` sync (`Commit` maxima 1.0–11.2 ms
   in `validate`, `authority`, `sync_apply` and a few WAL appends' own holds of 1–5 ms, not
   attributed below the phase).
5. **Pages** (`sim.rs` rule 9): 64 KiB full pages behind `Arc`, shared by current and durable
   content, and an owned tail (grown by doubling within the first page, a whole page at once
   after it); a sync of an append-only file shares new pages and copies the tail's new bytes.
   Failed syncs (lost bytes), crash copies, `read_all` and `overwrite` still copy, as they did.
   `heap_bytes` counts a shared page once. The allocation test needs `stats_alloc` as a
   dev-dependency of `rizzdb-log` (already in the workspace).

**Item 8** (decided by agent judgment (delegated 2026-11-02); results in
[Phase 13 results](../experiments/phase-13-results.md)):

1. **The 4× run is `rizzdb-memory larger-than-memory`**, not `rizzdb-experiment`: it needs the
   counting global allocator (`stats_alloc`), and putting that into `rizzdb-experiment` would
   add an atomic per allocation to every latency measurement. Its digest file holds 16 bytes
   per key (version with deleted and previously-deleted flags, check value), read and written
   with `pread`/`pwrite`; each key has one writer, which stores the new state before it
   commits, so a reader accepts versions between its digest reads before and after the read.
   The run drops the engine without a final checkpoint, so the reopen replays the WAL tail.
2. **`Txn::scan_chunk(t, after, max)`** (new public read): bounded `RowId` ranges for the 4×
   run and `lsm-reads`; it does not overlay the transaction's own writes and refuses a table
   the transaction wrote (`Unsupported`). Since the review (M1, M2) `max` is clamped to
   `work_batch` (ADR-0019; a chunk may then hold fewer than `max` rows with `resume_after` set)
   and `max == 0` is `Unsupported` on every authority.
3. **Read counters:** the Bloom probes, negatives and false positives of runs that read through
   a block cache are counted in the cache's `CacheStats` (one shared counter set per engine;
   a "false positive" is a probe that passed but found no entry at or below the read
   timestamp, an upper bound); `LsmStatus` gained `metadata_bytes` and `run_bytes`,
   `LsmStats` `flush_bytes`, `compaction_bytes`, `compactions_by_kind` and
   `compaction_bytes_by_level`; `Engine::lsm_cache_stats`.
4. **`lsm-reads`** deletes every tenth key before settling (absent keys inside the runs' key
   ranges, so the filter is probed), and reopens the engine per read kind for a cold pass,
   then repeats it warm. **`help-tail`** measures single-row inserts without an executor;
   insert-only keys make its compactions trivial moves, so a help call that merges L0 into L1
   is not measured (open). **`oversized-reopen`** measures the replay heap of segments written
   under a larger budget's cap.
5. **Latency runs with LSM tables settle storage before the window** (no effect measured: the
   setup already leaves nothing due) and accept `--checkpoint-seconds` (0: only the engine's
   checkpoint task).
6. **Missed target: P1 exit criterion 5** (write amplification 43–45× the WAL-only figure in
   the L1 run, target 10×; reference 57×). Attributed to level-0 compactions rewriting the
   whole L1 after small checkpoint-forced flushes, and to tombstone push-downs of every
   flushed key-tree run. Not fixed in item 8 (specified compaction policy; a spec revision with
   its own review). **Updated:** fixed in this phase by work item 9 (decided by agent judgment,
   delegated 2026-11-02; amendment reviewed, Review log): 6.8–7.4× debt-inclusive over 600 s
   (exit criterion 11, met; the item 8 binary 40.0× over the same window); item 8's 60-s
   command gives 17.6× (its window holds both trees' level-0 compactions after one flush;
   recorded for the P1 joint review); at 100 commits/s 36.5× remains (rate dependence, open for
   Phase 17).
7. **Other open findings for Phase 17:** residual `Commit` maxima of 2–5 ms (LSM) and 6–17 ms
   (reference) attributed to phases (`validate`, `sync_apply`) but not below; a 43-ms hold in
   a 300-s run with two slow phases at once (a thread stall); a reopen of segments written
   under a larger cap peaks at 160.6 MB (154.2 MB above the heap before it, review re-run;
   above `budget + 64 MiB`); compaction inputs stay on
   disk until the next checkpoint's cleanup (2.1–2.3× the named run bytes in the 4× run); LSM
   point reads cost 5–20× the reference's (a miss decodes a whole block), saturated commits
   18 k/s against 41 k/s.
8. **Test race fixed:** `lsm_storage.rs`
   `a_panicked_checkpoint_task_hands_its_checkpoints_to_the_storage_tasks` asserted the table
   still entry-less right after the checkpoint task's panic, but a storage task may already
   have run the handed-over checkpoint (1 failure in 30 runs with `RIZZDB_LSM_TINY=1`, found in
   this item's definition-of-done run); the assertion is removed, the hand-over is still
   asserted (30/30 after the fix).

**Item 9** (decided by agent judgment (delegated 2026-11-02); results in
[Phase 13 results](../experiments/phase-13-results.md)):

1. **Rule A** (`lsm.rs`): `begin_checkpoint` reads the entry, the root's uninstalled count and
   newest frozen memtable before taking the writer; `keeps_wal` iff the active memtable is
   non-empty, the table has an entry and no uninstalled runs, the storage has started and
   `wal_position − base < checkpoint_wal_bytes / 2`. `Frozen::freeze_wal` is read at every freeze;
   `replay_wal` is raised by a durable flush install (step 4) to its memtable's `freeze_wal` and by
   `installed` when the installed entry's `replay_from` reached the last capture's `C` (the
   capture records its token, `C`, live bytes and WAL position). `LsmEnv::wal` is a `OnceLock`
   set by `EngineInner::from_parts` (debug-asserted to be set once per environment). The
   engine's carry-forward of a clean ticket that keeps the WAL is `RaiseReplayFrom { ts: 0,
   next_sequence: 0 }`; `write_checkpoint` returns the same after its frozen flushes.
2. **`Engine::checkpoint_flushing`** freezes each LSM table in its own maintenance-priority
   commit section (`lsm_freeze`'s path), then runs `checkpoint()`; commits between the freezes
   and the capture land in new memtables, which the checkpoint may keep.
3. **Rule B** (`compact.rs`): `Picker::pick_with(.., traffic)`; under traffic a level-0
   push-down candidate is skipped unless its plan is a trivial move. The authority's traffic
   flag is "the root's active memtable has a first entry, or a frozen memtable exists";
   since the code review of item 9 (M1) it is per tree (`LsmAuthority::tree_traffic`: row
   versions, or key entries, in the active or a frozen memtable).
4. **Debt-inclusive figure** (`experiments.rs` `Latencies::write_amplification_with_debt`):
   after the window, `checkpoint_flushing()`, `lsm_drain_level0` (both trees, `Picker::level0`:
   every level-0 run into L1, a merge or a trivial move by the usual rule), `settle_storage`,
   `checkpoint()`; the bytes appended to id-named files and manifests meanwhile are added to the
   window's numerator.
5. **Tests adjusted** (they relied on a checkpoint flushing a small memtable; each still
   asserts what it was written for): `lsm::tests::lsm_authority_equals_the_reference` (freezes
   before its final checkpoint; the fixture's carry-forward mirrors the engine's);
   `lsm_campaign.rs` `a_checkpoint_with_frozen_memtables_and_a_clean_table_crashed_at_every_operation`
   (the post-check asserts the active memtable held and the entry at the second freeze point);
   `lsm_storage.rs` `a_failed_checkpoint_retires_no_durably_installed_run` (the failing table is
   frozen, so its `write_checkpoint` runs and fails), `a_fresh_table_with_tiny_memtables_takes_thousands_of_commits`
   (`checkpoint_flushing` before the reopen that must replay nothing),
   `the_age_rule_freezes_and_flushes_an_old_memtable` (the WAL is released up to the age flush's
   point; the later commits are held); `crash_loop.rs` pins seed 278 for the LSM loop (seed 10 no
   longer reaches the `A + 1` path in 8 iterations; the path is rare: before the change 1 of seeds
   10–49 reached it); the LSM differential suite (`engine_matches_model_on_10k_histories`) runs a
   third of its histories each with the standard bound, 2 KiB and 8 KiB. `lsm-reads` and the V4 memory run's
   post-load checkpoint use `checkpoint_flushing` (the 4× run has none; the first version of
   this note said "the 4× run's", corrected in the code review of item 9).
6. **New tests:** `lsm::tests::checkpoints_keep_small_memtables_in_the_wal`,
   `held_tickets_keep_newer_flush_installs_and_measure_from_replay_from` (a flush install between
   capture and install; the late first write after a flush),
   `no_level_zero_push_down_while_the_tree_has_traffic`; `tests/lsm_checkpoint_wal.rs`
   (`checkpoints_keep_small_memtables_and_follow_idle_tables`, `the_wal_held_back_stays_bounded`
   with the checkpoint task, `SimClock` and a write 0.6 of the bound after every checkpoint,
   `a_checkpoint_with_a_held_table_crashed_at_every_operation`: a mixed database, a held table
   with a `CreateIndex` and a `CreateTable` after its `replay_from`, a table frozen by the bound,
   a full-state and a clean table; no checkpoint-hook commits here: the existing
   `checkpoint.rs` `…_with_lsm` interleaving test now runs with held memtables); `tree.rs`
   (`traffic` in the harness and the op mix, the termination proptest under traffic then
   without, `under_traffic_level_zero_tombstones_wait_for_the_score`). The recovery row (a bad
   record between a held table's `replay_from` and `checkpoint_ts`) is 13a's rule, already tested
   at the log level by `rizzdb-log` `recovery_v2.rs`
   `stop_before_cannot_drop_a_record_a_component_holds`; no new path. Hand-checked must-fail:
   the picker ignoring `traffic` fails four `tree.rs` tests; the authority's flag forced off fails
   the authority test; the WAL bound disabled fails the bound, unit and crash tests; the engine
   carrying a held ticket with `RaiseReplayFrom(C)` fails the end-to-end, crash and age-rule
   tests.
7. **Test race fixed:** `lsm_storage.rs`
   `a_panicked_checkpoint_task_hands_its_checkpoints_to_the_storage_tasks` read the executor's
   panic list right after the task's dead flag, but the task sets the flag before it resumes the
   panic, so the executor records it a moment later (1 failure in this item's
   definition-of-done run); the test now waits for the record.
8. **Results** ([Phase 13 results](../experiments/phase-13-results.md), item 9; release
   `4d4da8b`): debt-inclusive write amplification over 600 s 7.43× / 6.82× / 7.13× (plain 6.34 /
   5.73 / 6.04×; target 10×; the item 8 binary 40.0×); 60 s 17.6–17.7× (plain), 27.1×
   (debt-inclusive); 2 M rows 8.72×; 100 commits/s 46.1× (limitation). Latency (60 s): commit
   p99 414–663 µs, p99.9 holds unchanged, no stall, `section_io` 0; help tail seed 1 within about
   10 % of item 8; crash loop `--storage lsm` seeds 1–10 × 20: 20/20 each. Definition of done
   (all eight commands) green at `4d4da8b` before the push.
9. **One agent review round** on the amendment (Review log, rows "9 (spec)"); no second round:
   the fixes changed a measurement point, a bound's base and test rows, not the design. The
   item's code goes to the agent code review of the commit range next (process step 3).
10. **Code review of the item** (Review log, rows "9 (code)"): rule B's traffic flag is per tree;
    the level-0 drain repeats until level 0 of both trees is empty (asserted by the harness);
    `LsmEnv::wal` reuse is a hard error; `checkpoint_flushing`'s documentation and the WAL bound
    are qualified (concurrent commits, frames in flight); new tests (a failed checkpoint with a
    held ticket, a reopen after the bounded-WAL run, a trivial level-0 move under traffic, the
    `A + 1` path deterministically, `LsmStats::wal_bound_freezes` asserted); the latency run's
    `--l0-phase K` varies the window's level-0 start point. Re-measured (release `7113fd6`, K = 1,
    2, 3): 5.55× / 5.64× / 5.71× debt-inclusive; with item 9's three K = 0 runs, 5.6–7.4× over
    four start points. The debt-inclusive figure is not strictly an upper bound (deeper merges
    are charged only when their score is due). **P1 exit criterion 5** (decided by agent
    judgment (delegated 2026-11-02), flagged for the P1 joint review): met at the L1 workload's
    rate; the rate dependence (100 commits/s: 36.5×) and the size dependence (7.1× at 1 M → 8.7×
    at 2 M rows) are open for Phase 17 (results, P1 plan).

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review 1 | 13b-1 (critical) a flush of a table created after the current manifest edits an entry that does not exist | Only tables the manifest names flush; the first freeze of a newer table forces a checkpoint, whose `write_checkpoint` returns `Replace` with its L0 runs; crash test |
| spec | agent review 1 | 13b-2 (high) inline replay flushes install manifests mid-replay, conflicting with `StopBefore` | Replay only freezes and spills runs; the re-persist installs them; no manifest mid-replay; test |
| spec | agent review 1 | 13b-3 (high) conversion vs replay order; P0 tables have no `.tbl` to convert | Conversion (opt-in, 13b-18) installs the converted entry before replay; P0 tables convert from `legacy` |
| spec | agent review 1 | 13b-4 (high) GC compaction never terminates on tombstones above their base level | Count only base-level-droppable tombstones at pick time; push tombstone-heavy runs down; termination proptest |
| spec | agent review 1 | 13b-5 (high) a helping committer can livelock on another table's work | Help runs `maintain_storage_for` the table the stall rule picks; timeout still applies |
| spec | agent review 1 | 13b-6 (high) `get_by_key` miss reported as corruption for an excluded reader | One root for both trees; corruption only if `T ≥ version_horizon`, else `SnapshotTooOld` confirmed by the leave check; test |
| spec | agent review 1 | 13b-7 (medium-high) `retained_values` may return an `applied_through` its root does not cover | Load `applied` (Acquire) before the root; loom model 6 |
| spec | agent review 1 | 13b-8 (medium) `max_frozen` treated as hard though freezes bypass the stall | Soft limit stated, frozen list bounded and asserted, freeze cost O(frozen); test with more than 2 frozen; one large transaction in one memtable noted |
| spec | agent review 1 | 13b-9 (medium) O(runs) work and root drops under `install` | New `Version` built under the manifest mutex; O(1) swap under `install`; swapped-out roots dropped after release |
| spec | agent review 1 | 13b-10 (medium) in-progress flush restarted or raced by checkpoint and helpers | Shared `flush_state` behind the `flush` mutex, driven to completion by any holder; install checks `f` is still the oldest frozen |
| spec | agent review 1 | 13b-11 (medium) commits to a table with a corrupt tree fill memtables that can never flush | Fail fast in `prepare` with `StorageCorrupted`; excluded from the global write-buffer rule; test |
| spec | agent review 1 | 13b-12 (medium) stall wait can lose a wake-up | Condvar with a generation counter; loom model 5 |
| spec | agent review 1 | 13b-13 (medium) retained-log shift coarsens new entries only and is unbounded in effect | Pairwise merging of the oldest entries outside the commit section, ≤ N per hold, to `RETAINED_CAP / 2`; unit test with cap 8 |
| spec | agent review 1 | 13b-14 (high) the 4× criterion ignores reopen memory and run metadata | Segment size capped at `max(1 MiB, budget / 16)` with LSM tables (agent's call over streaming frames: keeps 13a's reader); heap bound checked during replay; metadata ceiling `budget / 4` asserted and recorded |
| spec | agent review 1 | 13b-15 (medium) the narrowing of P1 exit criterion 2 (no representations in the 4× run) is not recorded | Recorded in `docs/p1-plan.md` (Phase 13 note); Phase 14's exit gains a 4× run with one projection and one index |
| spec | agent review 1 | 13b-16 (medium) help path undocumented and unbounded; compaction steps bounded only by output | Documented on `EngineConfig::executor`; a help call is one flush plus steps to get below `l0_stop`; help-path tail measured; steps bounded by entries read too |
| spec | agent review 1 | 13b-17 (medium) tiny LSM settings exercised only by selected tests | CI job running the workspace with `RIZZDB_LSM_TINY=1`, threaded stress included |
| spec | agent review 1 | 13b-18 (medium) automatic conversion at open is irreversible | New tables default to LSM; converting existing full-state and P0 tables is opt-in (`LsmConfig::convert_full_state`); no LSM → full-state export in 13b (agent's call) |
| spec | agent review 1 | 13b-19 (low-medium) `Txn::prepare`'s new error paths unstated | Stated: stall, corrupt table, help I/O; nothing written, `Io`/`WriteStalled` retryable, no poisoning |
| spec | agent review 1 | 13b-20 (medium) tests for the findings; acceptance placement; anatomy investigation late | Test rows added; LSM-vs-reference differential in item 5 and flush crash-at-every-op in item 6 acceptance; anatomy and `SimVfs` paging split into early item 2a |
| spec | agent review 2 | 13b-2.1 (critical) spilled replay runs were not named by the re-persist (lost on reopen) | 13a's `ComponentEdit::AddL0Runs`; re-persist adds every spilled run; spill → re-persist → reopen test |
| spec | agent review 2 | 13b-2.2 / 13b-2.9 (partial) P0 conversion before replay; no export | Conversion dropped from Phase 13 (scope decision): existing tables stay full-state, mixed databases supported and tested; deferred, joint-review item |
| spec | agent review 2 | 13b-2.3 (high) flush step 0 could deadlock (forced checkpoint under the `flush` mutex) | Forced checkpoint started without any LSM lock; edge checkpoint-run → `flush`; lock-rank test |
| spec | agent review 2 | 13b-2.4 (medium-high) a `Replace` result published outside the manifest mutex | Only `installed()` publishes, under the manifest mutex; `Version` built outside `install`, O(1) swap; 13a wording updated |
| spec | agent review 2 | 13b-2.5 (medium-high) compaction state per storage step, two compactions of one tree possible | Per-tree compaction mutex holding the state; one compaction per tree; test |
| spec | agent review 2 | 13b-2.6 (medium) the segment cap changes latency runs silently | Every latency run records its segment size; comparisons at equal sizes; oversized-segment reopen reported |
| spec | agent review 2 | 13b-2.7 (low-medium) `get_by_key` horizon loaded before the miss | Loaded (Acquire) after the miss; deterministic hook test |
| spec | agent review 2 | 13b-2.8 (low-medium) help cost unstated; help could checkpoint in `commit()`; `SimClock` waits | Cost stated; never a checkpoint in `commit()` (wait or `WriteStalled`); waits in 10 ms slices re-reading the clock plus a `SimClock` notify hook |
| spec | agent review 2 | 13b-2.9 (low) decoded index exceeds the metadata bound; push-down of young runs | Flat index blocks searched in place via an offset array; push-down requires `max_ts ≤ H` |
| spec | agent review 2 | 13b-2.10 (medium) engine differential in item 5 lacks storage tasks; item 2a mixes independent work | Engine differential moved to item 6 (item 5 keeps the authority proptest with test hooks); 2a split into 2a (anatomy, early) and 2b (paging, after item 2) |
| spec | agent review 3 | 13b-3.1 (high) entry-less LSM tables stall commits without an executor | Flushed like replay spills (in-memory install, no manifest write, `replay_from` unchanged); the next checkpoint names them with one `AddL0Runs`; no-executor and crash tests |
| spec | agent review 3 | 13b-3.2 (medium) storage work could run between `end_replay` and the re-persist install | Tasks, `maintain_storage` and help start only after the re-persist; crash test in that window |
| spec | agent review 3 | 13b-3.3 (medium) storage kind of tables created in a replayed tail; budget freezes during replay break the lease formula | `CreateTable` `kind_version` 2 records the storage kind (version 1 = reference); budget and age freezes disabled during replay; tests |
| spec | 13a item 5b review | (low) 13a's `AddL0Runs` creates a missing entry, while `plan`'s `check_entries` and `EngineReplay::open` require entries for exactly the tables of the catalog at `checkpoint_ts` | Resolved (agent judgment, delegated 2026-11-02): `AddL0Runs` edits existing entries only; an entry-less table's first entry is a checkpoint's `Replace(LsmEntry)` at `C ≥ created_at` naming runs with `freeze_ts ≤ C`; later in-memory runs stay uninstalled until the next install names them; `ComponentEdit::apply` changed in item 5; items 5–6 acceptance extended |
| 2–3 | agent code review | (high) the delta-log and key-log loom models never ran in CI or the definition of done (`.github/workflows/ci.yml:27`, `AGENTS.md:23`: `-p rizzdb-txn` only) | Fixed in 6e9220c: the loom step and the DoD command run `cargo test -p rizzdb-txn -p rizzdb-column -p rizzdb-lsm --release --lib loom` |
| 3 | agent code review | (high) `RowSet` (`rizzdb-column` `log.rs:57-136`) assumed dense sequences: an LSM memtable over an empty segment gets sparse updates of old rows, each first-touched leaf allocated ~24 KiB, so `heap_bytes` (`view.rs:368`) froze memtables after ~700 distinct-leaf updates; the top-array copy was O(max_seq / 1 Mi) in the commit section | Fixed in 6e9220c: a radix tree grown at the top (inner nodes of 16 set-once slots, pages of 256 bits; 2 slots and 64 bits in tests and loom): a new root takes the old one as slot 0, O(1), nothing copied; lookups walk `height` levels (≤ 7 for 2³² rows); memory per touched row ≤ a page (48 B) plus an inner node (400 B) per level, shared by dense rows (~50 B per 256). Publication rule unchanged (every slot on the path set before the root). Test `row_set_heap_follows_rows_touched` (sparse strides 10⁶ and 10⁸: ≤ page + node per level per row, linear in rows); oracle proptests and the loom model (now growing the tree after publication; hand-checked again) pass |
| 3 | agent code review | (medium) block-cache charge = 2 × encoded length (`cache.rs:25`) underestimated wide, NULL, bool and short-text rows ~4× | Fixed in 6e9220c: `Block::decode` computes the charge from the decoded sizes (`Arc<Block>`, key/offset/ts/value arrays, each row's `Arc<[Value]>` and text/JSON `Arc<str>`s); `tests/block_charge.rs` adds wide all-NULL, bool and short-text rows: decoded/charge 0.98–1.00 for all six shapes |
| 2 | agent code review | (low-medium) open-time checks did not tie the skipping properties to the data (`run.rs:994-1022`) | Fixed in 6e9220c: `read_block(0)` checks its first key is `min_key` (the last key is `max_key` through the index, checked at open); open checks `blocks ≤ entries ≤ blocks × 1 024` and `filter.bits() ≥ distinct_keys`; debug builds check a full scan's entry count against `props.entries`; all `StorageCorrupted`; test `properties_are_tied_to_the_data` with CRC-valid recrafted runs |
| 3 | agent code review | (low) the key-log loom model (`keylog.rs:629-657`) explored almost nothing | Fixed in 6e9220c: chunks of 2 slots, a root published mid-chunk, an append into the shared chunk after it, then a new chunk and a seal; the reader loads two roots and checks both against the model; hand-checked: fails (unset slot) when a root covering an entry is published before the append |
| spec | agent code review (13b item 1 / spec) | (high) a run flushed in memory between a creating checkpoint's capture and its install can be lost: `begin_checkpoint`'s `dirty = frozen list non-empty` makes the table clean at the next checkpoint C2, whose `RaiseReplayFrom(C2)` drops the WAL holding the run's data while no manifest names it; also `needs_write` (entry-less) did not imply `dirty` | Specified (agent judgment): `dirty = needs_write() \|\| !frozen.is_empty() \|\| !uninstalled.is_empty()` (read from the root); with an entry and nothing frozen `≤ C`, `write_checkpoint` returns `AddL0Runs { uninstalled ≤ C, ts: C }` (`Replace` for an entry-less table); `AddL0Runs` skips runs already named and moves `live_bytes`/`next_sequence` only at `ts ≥ replay_from`; the scenario added to items 5 and 6 acceptance |
| spec | agent code review (13b item 1 / spec) | (high) step 0's in-memory install (no manifest mutex) races `installed`: a `Version` built before the in-memory install appended a run is swapped in after it, so the run leaves the root while staying in `uninstalled`, or a flush decides "in memory" after the creating entry was installed | Specified: step 0's in-memory installs take the manifest mutex (`flush` → manifest → `install`, lock order updated) and decide "entry → `AddL0Runs`, else in memory" under it; step 4 publishes through `installed`, the only place runs leave `uninstalled`; deterministic hook test between `installed`'s `Version` build and swap in item 6 acceptance |
| spec | agent code review (13b item 1 / spec) | (medium-high) a failed checkpoint retires every id in `ComponentFiles::created`, including runs that `write_checkpoint`'s flushes installed durably or in memory, so cleanup could delete files the manifest will name or a root reads | Specified: flush outputs are allocated and owned by the flush (`flush_state`), never recorded in a checkpoint's `created` (only system and full-state files are); only the flush's own error path retires them; an entry-less table's checkpoint flushes are in-memory installs that survive a failed checkpoint and are named by the next one; failure tests in item 6 acceptance |
| 1 | agent code review | (medium) a projection compaction whose build fails with a permanent read error re-requests itself and reports progress, so the executor busy-loops (`projection.rs` `swap_projection` error arm, `maintain_projection`) | Fixed in b3834e2: the `k`-th consecutive failure backs off `rebuild_backoff × 2^(k−1)` (clock seam), the request stays pending, the step reports no progress meanwhile; test `a_failed_projection_compaction_backs_off` (hand-checked: fails without the backoff check) |
| 1 | agent code review | (low) `Txn::prepare` ran `admit_write` before the liveness check, so an expired or excluded transaction could report an admission error (`txn.rs` `prepare`) | Fixed in b3834e2: `enter()` before the admissions and again after them (item 6's stall wait); test `prepare_checks_liveness_around_the_admission` (hand-checked: fails without the first check; the second is also covered by the commit section's check) |
| 1 | agent code review | (low) `WriteStalled` (`error.rs`) and the spec said the transaction "may be retried", but `commit` consumes it | Fixed in b3834e2: a retry runs the work in a new transaction (as after `WriteConflict`), in `error.rs`, the spec's error list and `prepare`'s paragraph |
| 1 | agent code review | (tests) missing: the compaction error path; index rechecks and row-store fetches under faults; the excluded reader for insert/update/delete; checkpoint failures checking the created files are deleted, with another table's file written first | Fixed in b3834e2: `tests/read_errors.rs` `a_failed_projection_compaction_backs_off`, `index_queries_surface_read_errors_of_rechecks_and_fetches` (`index_lookup` and `facet_counts` rechecks, `fetch_from_store`), `an_excluded_reader_reports_snapshot_too_old_before_the_read_error` (get, insert, update, delete), `a_checkpoint_read_error_installs_nothing` and `a_checkpoint_failing_after_another_tables_file_retires_it` (the attempt's system and table files exist after the failure and are gone after the next checkpoint's cleanup; exactly the referenced id-named files remain) |
| 4 | agent code review | (tests, medium) the proptests barely reached below L1; two mutations survived: `.take(1)` on the per-key base check (`compact.rs:245`) and removing the older-L0 part of the base check | Fixed in be12169: `deep_trees_read_equal_the_model_and_settle` (256-byte L1 target, larger key space, longer histories; asserts depth ≥ 3 before settling in ≥ half the cases, ~30 of 32 observed, then settles and checks no GC or push-down candidate is left); `a_merge_into_l2_keeps_a_tombstone_over_a_value_deeper_than_l3` (value at L3, L4, L5); `a_level_zero_tombstone_over_an_older_level_zero_run_is_pushed_down_not_collected`; `tombstones_are_pushed_down_level_by_level` (L1 → L2 → L3 by merges, and by trivial moves into an L4 merge); `every_kind_occurs_in_random_histories` counts kinds per level (push-down from L ≥ 1, GC at L ≥ 2, merge from L ≥ 2, trivial move from L ≥ 1). Hand-checked: `.take(1)` fails three tests; removing the per-key older-L0 check fails the level-0 GC test; removing the pick-time older-L0 check in `at_base` (`compact.rs:128`, which survived before) fails the new push-down test |
| 4 | agent code review | (medium) the L0 compaction always rewrote every L0 run | Fixed in be12169: pairwise key-disjoint inputs without overlap in L1 and without shadowed entries or tombstones are a multi-run trivial move (source order holds by key disjointness); test `key_disjoint_level_zero_runs_move_together` (insert-only flushes; an overlapping flush makes it a merge) |
| 4 | agent code review | (medium) `Levels::find` was linear (`version.rs:211`), so the rebuild resolving every run through the current version was O(R²) under the manifest mutex | Fixed in be12169: `Levels` keeps a `FileId → (level, index)` map built with the levels; `find` is O(1), the rebuild O(R) |
| 4 | agent code review | (medium) `at_base` and `Levels::overlapping` scanned deeper levels linearly (`compact.rs:124-130`, `326-350`, `version.rs:249`), O(R) per run in GC picking | Fixed in be12169: `overlapping` and the new non-allocating `Levels::overlaps` binary-search levels ≥ 1; `at_base` is O(levels × log R) |
| 4 | agent code review | (low) `LevelEdit::is_current` (`version.rs:453-459`) only checked the removed runs, not the base-level sources fixed at pick time | Fixed in be12169: the edit carries the `deep_fingerprint` of its pick (levels ≥ 1); `is_current` rejects it if they changed; one compaction per tree documented on `LevelEdit`; a fingerprint over a counter (agent judgment: the crate is pure and the manifest has none; run ids are never reused); test in `shapes_and_stale_edits_are_rejected` (level-0 additions keep it current) |
| 4 | agent code review | (low) push-downs always rewrote even with nothing below in the next level | Fixed in be12169: a push-down without overlap in the next level is a trivial move, drops deferred to the base level (termination unchanged: entries move down); test `tombstones_are_pushed_down_level_by_level` |
| 5 | agent code review | (high, test strength) `tests/lsm.rs` `a_flush_waits_for_installed_and_its_run_is_never_lost` was not must-fail: the flush blocked in `allocate → lock_manifest` before writing a run | Fixed in 3debe40: flush hook between the job's end and `install_flush`; the flush's job finishes before the checkpoint's install (a full-state table written after the LSM table gives the point), it is released inside `installed`'s hook and waits at its install; `installed` adopts `component` and `uninstalled` after the hook (still under the manifest mutex). Hand-checked: the step-0 decision and in-memory install without the manifest mutex fail the test |
| 5 | agent code review | (medium) retained log unbounded under a stuck horizon (`lsm.rs` `prune`/`coarsen`): coarsening at most `max` merges per pass, always at the front | Fixed in 3debe40: `prune` reports `more` while the coarsening runs; the sweep removes the smallest-delta entries across the whole log (never adjacent, never the newest); test `the_retained_log_stays_bounded_under_a_stuck_horizon` |
| 5 | agent code review | (medium) `ApplyLevelEdit` did not validate the shape `Levels` builds; a bad edit was installed durably, then `installed` panicked and recovery rejected the manifest; `installed`'s `open_run` fallback did I/O under the manifest mutex | Fixed in 3debe40: `ComponentEdit::apply` checks level-0 strict timestamp order and runs named twice (levels ≥ 1 overlap was already checked) before the install; the fallback is a debug assertion plus `StorageCorrupted`; unit tests |
| 5 | agent code review | (low-medium) the replay spill checked the id lease once per apply, not per flush (`recovery.rs`, `lsm.rs` `spill`) | Fixed in 3debe40: `spill` checks the lease before every `flush_oldest` and stops (counted) when it is used up |
| 5 | agent code review | (low) a checkpoint's `AddL0Runs` failed spuriously when a step-4 flush named its runs and a compaction removed them between its write and its install | Fixed in 3debe40: below `replay_from`, runs at or below it are covered and dropped; test `a_checkpoint_after_a_flush_and_a_compaction_of_its_runs_installs` (fails without the rule) |
| 5 | agent code review | (low, tests) no concurrent checkpoint/flush/compaction test; the lost-run test failed before its reopen check when the dirty term was removed | Fixed in 3debe40: `checkpoints_flushes_and_compactions_run_concurrently` (real threads, crash, reopen, exact runs); the lost-run test asserts the reopen first (hand-checked: rows of f2 lost without the dirty term) |
| 5 | agent code review | (low) `rank::LSM` allowed equal ranks for the root cell under `install` | Fixed in 3debe40: root cells carry `rank::ROOT` (`LockStats::lock_ranked`); equal ranks are allowed only for `AUTHORITY` and `LEAF` |
| 6 | agent code review | (high) the budget rule (`storage.rs:272-291`) counted frozen bytes but froze the largest *active* memtable, so a slow frozen flush made it freeze tiny memtables in a busy loop | Fixed in 904b1f2: the rule compares the active memtables with `write_buffer / 2` (frozen bytes count only for the stall) and freezes a candidate below a quarter memtable only while nothing is frozen; test `a_slow_frozen_flush_does_not_make_the_budget_rule_freeze_tiny_memtables` (a second table's steps only, the frozen flush never runs) |
| 6 | agent code review | (medium) a panicking storage task (`executor.rs:110`, `spawn_storage_task`) left its table stalled until the timeout | Fixed in 904b1f2: the task step catches the panic, marks the table (`task_dead`), bumps the progress generation and resumes the panic; stalled committers of a dead task's table help; test `a_panicked_storage_task_makes_committers_help` |
| 6 | agent code review | (medium) failed checkpoints of the checkpoint task re-polled every 1 ms (`storage.rs:342-357`) | Fixed in 904b1f2: backoff `rebuild_backoff × 2^(k−1)` (clock seam, `retry_after`), the WAL mark and a pending request restored after a failure; `LsmStats::task_checkpoint_failures`; test `a_failing_checkpoint_task_backs_off` |
| 6 | agent code review | (medium) without an executor an entry-less table grew uninstalled runs and kept its WAL without bound (`lsm.rs:1293-1314`, `storage.rs:411-420`) | Fixed in 904b1f2: decided (agent judgment): a helper whose table has `l0_stop` uninstalled runs runs the checkpoint (no lock held; at most once per `l0_stop` flushes); recorded deviation from round 3, ADR-0014 amendment 12, spec "Write stall" amended, item 8 reports the tail; `a_fresh_table_with_tiny_memtables_takes_thousands_of_commits` now asserts uninstalled ≤ `l0_stop`, the entry created and the WAL released; `replay_spills_are_named_by_the_re_persist` raises `l0_stop` to keep its long tail |
| 6 | agent code review | (medium) `CheckedVfs` allowed every `sync_dir` in the commit section and could not see block-cache hits (`checked_vfs.rs:22,96`) | Fixed in 904b1f2: `sync_dir` allowed only right after a WAL operation of the same thread (the rollover's order); `BlockCache::with_guard` asserts (debug) no lookup or insert inside the commit section; test-only `LsmConfig::block_cache = false`; the LSM differential and work-bound tests run once more without the cache; unit test `a_directory_sync_not_after_the_wal_is_an_engine_bug` |
| 6 | agent code review | (low-medium) `stall_of` scanned every LSM table on every LSM commit (`storage.rs:421-433`) | Fixed in 904b1f2: an engine-wide memtable-bytes counter (updated by the deltas of every root publication) is checked first; the tables are scanned only above the write buffer |
| 6 | agent code review | (low) `RetainedLog::coarsen` (`lsm.rs:379`) copied the whole tail per hold | Fixed in 904b1f2: compacted in place within the window (the gap drained); the comment notes that the undercount can double per sweep across sweeps |
| 6 | agent code review | (low) a helper retrying a failing flush failed the user's commit with `Io` | Fixed in 904b1f2: a failed help step is waited out (`LsmStats::help_failures`); the commit fails with `WriteStalled` at `stall_timeout` (corruption and poisoning still return at once); test `a_failing_help_flush_is_waited_out_until_the_timeout` (`SimClock`) |
| 6 | agent code review | (tests) missing: cross-table budget help, help with a `SimClock` timeout | Fixed in 904b1f2: `budget_help_flushes_the_largest_other_table`, `a_failing_help_flush_is_waited_out_until_the_timeout` |
| 6 | agent code review | (flake, found while fixing) `lsm_authority_equals_the_reference` asserted that random 100-step histories contain a checkpoint (4 % per step: missed about 2 % of the time) | Fixed in 904b1f2: the history forces a freeze, a flush, a checkpoint and a GC step once each |
| 7 | agent code review | M1 (medium) the crash loop (`crash.rs` hook read/update, driver read and write-check `Io`, commit `Poisoned`/`Io`, failed checkpoint) treated any error as the halt, which could mask a lost or deleted run file (`open_read` of a missing file is `Io` without a halt) | Fixed in 096d184: `Io`/`Poisoned` accepted only `if vfs.halted()`, a checkpoint fails only with `Io` after the halt, the hook panics on anything else (incl. `StorageCorrupted`); `differential.rs` `engine_recovers_after_crash_to_a_model_state` records `halted()` after each operation (`execute_steps`) and asserts it for every `Failed(Io)`/`CommitFailed(Io)` |
| 7 | agent code review | M2 (medium) a failing help flush was retried every 10 ms wait slice (`storage.rs` `admit_lsm_write`; `flush_step`/`flush_oldest` skip `retry_at` for helpers) | Fixed in 096d184: after a failed help step the committer helps again only at the failed job's `retry_at` (`LsmAuthority::flush_retry_at` / `compaction_retry_at`), sleeping on `storage_progress` meanwhile; test `a_failing_help_flush_is_retried_only_after_its_backoff` (counts `.run` creations: 1, 2 after 10 ms, still 2 after 20 ms, 3 after 30 ms; hand-checked: fails without the gate) |
| 7 | agent code review | M3 (medium) `CheckedVfs`'s `sync_dir` test was vacuous (`list()` panicked first with a message matching "the directory") and `LAST_WAL` was never reset | Fixed in 096d184: a per-thread rollover state armed only by a WAL segment's `create` (+ header append) and `sync`, disarmed by `sync_dir` and by any other operation, reset at commit-section entry and exit (`locks::enter`, `SectionGuard::drop`); tests split: `listing_the_directory_in_the_commit_section_is_an_engine_bug` and `a_directory_sync_not_after_a_new_wal_segment_is_an_engine_bug` (distinct messages; the latter passes the rollover's `sync_dir`, then flags one after an old segment's append and sync, so it fails if the rule is removed), plus `the_rollover_state_is_reset_between_sections` |
| 7 | agent code review | LM1 (low-medium) the helper checkpoint (amendment 12) blocked on the checkpoint-run mutex (self-deadlock when a checkpoint hook's commit helps) and its cost was understated | Fixed in 096d184: `EngineInner::try_checkpoint` try-locks the mutex (skips while a checkpoint runs; the helper waits on progress) and re-checks `uninstalled ≥ l0_stop` under it; spec "Write stall" and ADR-0014 amendment 12 state the cost (a full engine checkpoint, incl. dirty full-state tables of a mixed database); test `a_helping_commit_inside_a_checkpoint_skips_the_helper_checkpoint` (hand-checked: the old call fails the lock-rank assertion, a deadlock in release builds) |
| 7 | agent code review | L1 (low) `RIZZDB_LSM_TINY` was read by `LsmConfig::default()` in release builds, so a measurement could run tiny | Fixed in 096d184, decided by agent judgment (delegated 2026-11-02): the variable applies in debug builds only (`cfg!(debug_assertions)`; the CI `lsm-tiny` job runs debug nextest); the bench uses `bench_lsm()` = `LsmConfig::standard()` unless `rizzdb-experiment --lsm tiny`, and every run prints `lsm config: …` |
| 7 | agent code review | L2 (low) `process_kill.rs` `runs_seen` could come from the parent's replay spills | Fixed in 096d184: the parent counts the row runs named by the child's durable manifest (`manifest_state_without_lsm_rows`) before the reopen |
| 7 | agent code review | L3 (low) two horizon tests ran on the reference only; no LSM counterpart of the checkpoint/WAL interleaving crash test | Fixed in 096d184: `gc_excludes_expired_read_write_pins_with_lsm`, `read_only_guarantee_then_revocation_over_budget_with_lsm` (only `version_count` gated; retained bytes equal); `crash_at_every_operation_of_a_checkpoint_wal_interleaving_with_lsm` (289 operations, 56 interleaved commits, 4 flushes, 21 torn-newer crash points; the halt-free run compares every LSM entry at its replay point) |
| 7 | agent code review | L4 (low) "at least one flush per history" was asserted only in aggregate; `installs_checked` counted checks that compared nothing | Notes claim fixed in 096d184 (94 of 10 000 histories have no flush; the suite now also asserts ≤ 2 % without one and reports the count); the crash loop counts `installs_checked` only when a table was compared (`installs_not_compared` the rest) and `lsm_components_checked` (now also at checkpoints and re-persists) is the headline metric |
| 7 | agent code review | L5 (low) the corrupt-block test's doc claimed a key in another run still reads, untested | Fixed in 096d184: a third run holds key 100; after the corruption it reads |
| 7 | agent code review | L6 (low) stale comments (`help()` "Never a checkpoint.", `stall_of`) | Fixed in 096d184 |
| 7 | agent code review | L7 (low) a panicking checkpoint task was not marked dead | Fixed in 096d184, decided by agent judgment (delegated 2026-11-02): the task step catches the panic, sets `checkpoint_task_dead` (`LsmStats`), bumps progress and resumes the panic; storage tasks then run due checkpoints (`checkpoint_step`, with its backoff), so entry-less tables get their entries; test `a_panicked_checkpoint_task_hands_its_checkpoints_to_the_storage_tasks` (hand-checked: fails without the hand-over) |
| 7 | agent code review | L8 (low) in-place `coarsen` moved O(min(start, n − end)) entries per hold under the `retained` mutex | Fixed in 096d184: the sweep's gap `[write, cursor)` travels with it (readers search both sides; a front gap is dropped in O(1) by `pop`), kept entries move down per window, the gap is drained only when that moves ≤ 2 × `max` entries (always at the sweep's end); a hold moves O(max), a sweep O(n); test `coarsening_moves_a_bounded_number_of_entries_per_hold` (instrumented move count, readers checked mid-sweep with pushes and pops); the cap-8 and stuck-horizon tests pass |
| 7 | agent code review | L9 (low) restoring an older WAL mark after a failed task checkpoint costs one extra checkpoint | Accepted: benign (one more checkpoint after the backoff, never a lost one) |
| 7 | agent code review | L10 (low) `pub #[doc(hidden)]` test hooks | Accepted: the repo's convention for engine test hooks (`lsm_freeze`, `set_checkpoint_hook`, …) |
| 7 | agent code review | L11 re-run the correctness run and the LSM crash loops at the final hash | Done at 096d184: see item 7 note 9 |
| 9 (spec) | agent review | 1 (high) the WAL bound measured lag from the memtable's first entry, but the WAL kept starts at `replay_from` (a late first write after a flush gives 2× the bound) | Fixed in the amendment: lag measured from the position at which `replay_from` stands (`replay_wal`, raised by flush installs to `Frozen::freeze_wal` and by checkpoint installs to the capture's position; the newest frozen memtable's `freeze_wal` if one is flushed by this checkpoint); bound restated (`1.5 ×` plus a segment and one checkpoint's frames); retention test with the late-first-write timing and `SimClock` |
| 9 (spec) | agent review | 2 (medium) an empty active memtable was ambiguous (could keep the WAL forever) | Fixed: `keeps_wal` iff non-empty and none of the four conditions; an empty one is carried with `RaiseReplayFrom(C)`; test: an idle table's `replay_from` follows the checkpoints |
| 9 (spec) | agent review | 3 (medium) contradiction with ADR-0018 "WAL retention"; wrong reference (amendment 9 vs the Decision's "Runs"); stale statements in the P1 plan, `checkpoint()` docs and `install_capture` | Fixed: ADR-0018 amendment note; reference corrected in ADR-0014 amendment 13 and the spec; P1 plan bullet amended; code comments in the implementation commit |
| 9 (spec) | agent review | 4 (medium-high) the 600-s window starts settled but its end leaves level-0 compactions and held memtables owed: biased low | Fixed: the harness's debt-inclusive figure (flushing checkpoint, level-0 drain of both trees whatever the score, settle; an upper bound) decides exit criterion 11; the item 8 binary is also run at 600 s |
| 9 (spec) | agent review | 5 (medium) the criterion silently moves from 60 s to 600 s; one database size; WA under rule A depends on the write rate | Window change recorded as a decision for the P1 joint review; one run at 2 M rows and one at 100 commits/s reported (no target); rate dependence recorded as a known limitation (spec, ADR-0014 amendment 13) for Phase 17; candidate (c) noted as not removing it |
| 9 (spec) | agent review | 6 (medium) `lsm-reads`, the 4× run and adjusted tests assumed checkpoint flushes | Fixed: `lsm-reads` setup and the 4× run's post-load checkpoint use `checkpoint_flushing()`; the 4× workload has only the checkpoint task (bound applies); adjusted tests assert the flushes |
| 9 (spec) | agent review | 7 (medium) no way to force a full flush | Fixed: public `Engine::checkpoint_flushing()`; `checkpoint()` documents the replay bound |
| 9 (spec) | agent review | 8 (low-medium) records in `(min_replay_from, max replay_from]` must stay intact longer | Stated in the amendment ("Recovery reads more WAL"); the test row names 13a's log-level test of the rule (`stop_before_cannot_drop_a_record_a_component_holds`), the engine path is unchanged |
| 9 (spec) | agent review | 9 (low) WAL counter source underspecified (an env reused across opens) | Specified: one counter per engine open, set when its WAL is ready (debug-asserted single set); replayed memtables read 0 and are frozen by the re-persist |
| 9 (spec) | agent review | 10 (low) test gaps: mixed database and catalog records in the crash row, a flush between capture and install, a failed held checkpoint, randomized `checkpoint_wal_bytes`, adversarial retention timing | Fixed: test-plan rows extended accordingly |
| 9 (spec) | agent review | 11 (low) rule B also blocked trivial (free) push-downs; "level-0 push-down" ambiguous | Fixed: a level-0 push-down that is a trivial move is allowed under traffic; stated that it is the compaction of every level-0 run |
| 9 (spec) | agent review | 12 (low) status, review log, an unsupported "40 %" claim, forward note for Phases 14 and 16 | Fixed: status line amended, this round logged, the claim replaced by the counts the results give, forward note added |
| 2a, 2b, 8 | agent code review | H1 (high) `sim.rs` `SimVfs::lock` took `Instant::now()` before acquiring the mutex, so a waiter's recorded hold included its wait; the 2a table, its "WAL append itself held 9–18 ms" claim and page-fault hypothesis, the 0.48 ms figure and `simvfs_overlap` (tautological: the commit's own WAL append counted) rested on it | Verified and fixed in a483104: a hold starts at the acquisition, the longest wait is recorded apart (`SimVfs::take_holds`), test `a_waiters_hold_excludes_its_wait` (fails with the old timing); `simvfs_overlap` counts holds without the wait, split into holds on other files than the WAL and waits (unit test). Re-measured with `2798e1d` and `07587dd` plus the fix (scratch worktrees), reference, 4 MiB and 1 MiB × 3 each: the checkpoint-window maxima are WAL appends **waiting** 7.5–28.5 ms for the `.tbl` `sync` (append's own holds ≤ 4.3 ms, never in a checkpoint window); claim and hypothesis withdrawn, results and implementation note 4 rewritten; the 0.48 ms figure replaced (0.44–5.3 ms, WAL appends' own holds outside checkpoint windows, not attributed) |
| 2a, 2b, 8 | agent code review | M1 (medium) `Txn::scan_chunk` passed caller `max` to the authority: one reference-authority read-lock hold walked `max` chains (ADR-0019) | Verified and fixed in f1385e8: clamped to `work_batch`, documented (a chunk may hold fewer than `max` rows while `resume_after` is `Some`); test `work_bound.rs` `scan_chunk_is_clamped_to_the_work_batch` (`Authority` `max_work` = `work_batch` for N and 7; fails without the clamp); `lsm-reads`' 10 000 range reads ten chunks |
| 2a, 2b, 8 | agent code review | M2 (medium) `scan_chunk(max = 0)` returned `resume_after: None` (reads as the end of the table) | Verified and fixed in f1385e8: `Unsupported` on every authority (reference, LSM, columnar) and `Txn::scan_chunk`; tests in `lsm::tests` (both authorities) and `work_bound.rs` |
| 2a, 2b, 8 | agent code review | M3 (medium) the 4× run did not digest-check key ranges, `RowId` chunks or absent `RowId` point reads, and accepted absence whenever versions differed | Verified and fixed in 4a136c0: ranges check every key with before/after digest states (absent keys allowed-absent), chunks read twice and checked (strictly increasing ids, version bounds), absent `RowId` reads checked; absence allowed only if absent in d1 or d2, `PREV_DELETED`, or `ver(d2) > ver(d1) + 1` (unit test). Re-run once (seed 1, release): all reads checked, no mismatch, criterion 5 still met (results) |
| 2a, 2b, 8 | agent code review | L1 (low) anatomy recorded inside the commit section (`CommitGuard::drop`) | Fixed in a4b28bf: `Recorder::finish` ends the hold before the release and returns it; `AnatomyStats::record` runs after the release |
| 2a, 2b, 8 | agent code review | L2 (low) failed commits attributed validate time to `Publication` | Fixed in a4b28bf: `Validate` marked before the early return; the rest of a commit's hold is publication only once the WAL write was marked; test `engine.rs` `a_failed_validation_is_validate_time_in_the_anatomy` |
| 2a, 2b, 8 | agent code review | L3 (low) results numbers without code: "40 000 distinct blocks, about 400 MB", "23 ns per clock read", "P0 58×", oversized-reopen peak without the base; criterion 5 "on disk" vs `live_bytes` | Docs commit: the block estimate replaced by the counters' figures and labelled; clock read measured (19–20 ns per `Instant::now()`, scratch loop); P0 58× cited (Phase 7 results, 134 / 2.32); the oversized reopen reports its peak above the base (4a136c0; re-run 154.2 MB); criterion 5 states it counts `live_bytes`, and the 4× run reports the run and WAL bytes on disk after the load (4a136c0; 341.9 MB of runs) |
| 2a, 2b, 8 | agent code review | L4 (low) `a_panicked_checkpoint_task_hands_its_checkpoints_to_the_storage_tasks` inferred the hand-over | Fixed in a4b28bf (current state read: item 9's 6406361 had added the wait for the panic record): `LsmStats::storage_task_checkpoints` counts checkpoints storage tasks run for a dead checkpoint task; the test waits for it to reach 1 |
| 2a, 2b, 8 | agent code review | L5 (low) anatomy windows can exceed 1 s when straddling a checkpoint | Docs commit: stated in the results (window = one sample; up to a checkpoint longer) |
| 2a, 2b, 8 | agent code review | L6 (low) `Txn::scan_chunk` own-writes check was linear; doc did not say a chunk may hold fewer than `max` rows with `resume_after` set | Fixed in f1385e8: a `range` lookup on the write set; documented |
| 9 (code) | agent code review | M1 (medium) rule B's traffic flag was per table (`lsm.rs` `compact_step`), so update-only traffic held a key-tree level-0 push-down back while writes continued (the key tree gets no flush); the "Stall bounds" bullet was false for such a tree | Verified and fixed in e0d561a: `LsmAuthority::tree_traffic` (the tree's part of the active or a frozen memtable holds entries); spec rule B, "Stall bounds" and ADR-0014 amendment 14 (refinement note) per tree; `lsm::tests::no_level_zero_push_down_while_the_tree_has_traffic` covers key-tree traffic (held back) and update-only traffic (pushed down; fails with the table-wide flag) |
| 9 (code) | agent code review | M2 (medium) `lsm_drain_level0` could skip draining (a job in progress finished instead, a stale install), result ignored by the harness | Verified and fixed in 34b6aac: `compact_level0` finishes a job in progress and plans level 0 again after every install until it is empty (error after 64 rounds or with uninstalled runs or no entry); the harness asserts both trees' level 0 empty; test `the_level_zero_drain_empties_level_zero_of_both_trees` |
| 9 (code) | agent code review | M3 (medium) the three 600-s runs shared one start phase (three level-0 runs per tree); the debt-inclusive figure is not strictly an upper bound; P1 criterion 5 wording | Verified; 7113fd6 adds `--l0-phase K`; re-measured K = 1, 2, 3 (release, standard config, after the timing runs of the items 2a/2b/8 review): 5.55× / 5.64× / 5.71× debt-inclusive (5.6–7.4× over four start points); the upper-bound caveat stated in the spec and results; P1 criterion 5 recorded in the spec, results and P1 plan as met at the L1 rate, rate and size dependence open for Phase 17, decided by agent judgment (delegated 2026-11-02), flagged for the joint review |
| 9 (code) | agent code review | L1 (low) `checkpoint_flushing` doc overclaimed under concurrent commits | Fixed in 772972b by qualifying the doc (commits between a freeze and the capture land in a new memtable, which the checkpoint may keep); not by a forced freeze in the capture, decided by agent judgment (delegated 2026-11-02): the callers (setup, backup-style use) run it without concurrent commits, and a forced path would add a second freeze rule to the capture |
| 9 (code) | agent code review | L2 (low) WAL bound statement omitted frames in flight (Relaxed engine-wide counter) | Fixed in 772972b: spec "WAL retention bound", "Storage tasks" and `checkpoint()` doc state the frames in flight |
| 9 (code) | agent code review | L3 (low) `LsmEnv::wal` reuse only `debug_assert`ed | Fixed in 772972b: `assert!` in every build |
| 9 (code) | agent code review | L4 (low) crash-loop seed 278 without observed stats; seed load-bearing for the `A + 1` path | Fixed in 818ebfa: stats recorded (7 at `A`, 1 at `A + 1`, 7 checkpoints, 1 252 commits, 699 flushes, 130 compactions, 676 components); `checkpoint.rs` crash-at-every-operation interleaving asserts the `A + 1` path deterministically (12 crash points reference, 14 LSM) |
| 9 (code) | agent code review | L5 (low) test gaps: failed checkpoint with a held ticket; reopen after the bounded-WAL run; trivial level-0 move under traffic; WAL-bound freeze in tiny settings or the crash loop | Fixed in 1f3bafe: `a_failed_checkpoint_with_a_held_ticket_keeps_the_entry_and_the_wal`; `the_wal_held_back_stays_bounded` reopens and checks every row; `tree.rs` `under_traffic_a_trivial_level_zero_push_down_still_runs`; `LsmStats::wal_bound_freezes` asserted in the bounded-WAL test and in the crash-at-every-operation mixed checkpoint (deterministic, crash-tested) instead of tiny settings, decided by agent judgment (delegated 2026-11-02): a small `checkpoint_wal_bytes` in `LsmConfig::tiny()` was tried (the tiny job passed) but rarely reaches the bound with 4 KiB memtables, so it would change the whole job for little coverage |
| 9 (code) | agent code review | (agent, found while fixing) the spec and item 9 notes said the 4× run's post-load checkpoint uses `checkpoint_flushing`; the 4× run has no post-load checkpoint (4d4da8b changed the V4 memory run's) | Docs commit: wording corrected (design, work-item row, note 5) |

## Retro

- **Measure exit criteria before the last item, not in it.** Write amplification (P1 exit
  criterion 5) was first measured in item 8 and missed at 43–45×; the fix needed a policy
  amendment, a review round and a new work item (9). The cause (forced small flushes, L0
  push-down of tombstone-heavy runs) was visible from the design; a quick estimate of the
  per-flush rewrite cost (`1 + L1/(n·f)`) in the spec would have caught it.
- **A measurement window must cover the cycle it measures.** The 60-s window was shorter than one
  L0 compaction cycle (~240 s), so its figure was either 0 or a whole L1 rewrite. Phase 17 and
  later specs state the window against the cycle length and vary the start phase
  (`--l0-phase`).
- **Instrumentation needs its own review.** `SimVfs` hold timing counted lock waits as holds
  (2a review H1), which produced a wrong mechanism and a page-fault hypothesis in the results
  draft; the conclusion survived only by luck. Timing code gets a multi-threaded test that a
  waiter's wait is excluded.
- **Harness reads must be checked against an oracle, not only for consistency.** The 4× run's
  range and chunk reads were internally consistent but not digest-checked (8 review M3); now
  every read is checked with before/after version bounds.
- **Error paths in test harnesses hide bugs.** Accepting any `Io` as "the halt" (7 review M1)
  could mask a deleted run file; the rule is now "only after `halted()`", for every harness.
- **Per-table flags for per-tree state** (rule B traffic, 9 review M1) were a recurring shape
  of bug; the tree is the unit for L0 decisions.
- **One writer on `main`, reviewers read commits** worked: reviews ran concurrently with
  implementation or measurements without disturbing either, and fixes were queued to the
  single writer.
- **The crash-loop CI seed moved again (10 → 278)**; the A+1 path now also has a deterministic
  test, so the seed no longer carries it alone.
- **Open for Phase 17:** LSM point reads 5–20× and ranges 8–10× slower than the reference;
  saturated throughput 18k vs 41k commits/s; residual `Commit` hold maxima of 1–11 ms
  (validate, authority, sync apply, WAL appends outside checkpoint windows); write
  amplification's rate dependence (100 commits/s: 36.5×) and size dependence (8.7× at 2 M
  rows); retired runs stay on disk until the next checkpoint's cleanup (2.1–2.3×); oversized
  reopen heap 154 MB with 64 MiB segments; the help-path tail for an L0→L1 merge help was not
  measured (insert-only workload).
- **CI note:** `engine_recovers_after_crash_to_a_model_state` takes 420–480 s under
  `RIZZDB_LSM_TINY=1` on the agent VM; watch the CI timeout.
