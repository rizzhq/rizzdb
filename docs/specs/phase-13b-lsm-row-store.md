# Phase 13b — The LSM row-primary store

- **Status:** Draft
- **Plan section:** [P1 plan](../p1-plan.md), Phase 13 (second half; manifest v2 and recovery v2
  are [Phase 13a](phase-13a-manifest-v2-and-recovery-v2.md)); P1 exit criteria 1, 2 and 8 for
  row-primary tables; observation input to 4
- **ADRs:** 0014 (LSM row store; accepted with this spec, amendments below); relies on 0018 as
  accepted by 13a (components, manifest, recovery v2), 0013 (authority trait, refined here),
  0017 and 0019 as amended by Phase 10, 0016 as amended by Phase 11 (memtable structures,
  single writer, root cells; quoted where used), 0020 (schema version in runs)
- **RFC:** [0001](../rfcs/0001-storage-engine.md) sections 8.2, 8.5, questions 1, 7, 10
- **Inputs:** 13a; specs of Phases 8–11; [Phase 10 results](../experiments/phase-10-results.md)
  and [Phase 11 results](../experiments/phase-11-results.md) (open items: `Commit` hold maxima of
  15–38 ms in every mode, unattributed; forced follower-registration tail without a fixed cap);
  `crates/nexdb-column` (delta log), `crates/nexdb-txn` (`authority.rs`, `reference.rs`,
  `synchronous.rs`, `root.rs`, `lib.rs`), `crates/nexdb-bench`
- **Size:** L

## Goal and exit criteria

The row-primary authority becomes an **LSM tree implemented in NexDB** (ADR 0014): a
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
3. **Crash loop 20/20 with LSM tables** (`nexdb-experiment crash --storage lsm`): flushes,
   compactions, lease extensions and checkpoints interleaved with commits and GC; and the
   **process-kill test 20/20** with LSM tables on a real directory.
4. **Crash at every operation.** A `SimVfs` crash at every operation index of a flush, a
   compaction (merge and trivial move), a GC compaction, a checkpoint with frozen memtables, a
   recovery that flushes during replay, and an open that converts a full-state table: recovery
   equals the model at the recovered `visible_ts`, every acknowledged commit is present, and a
   second recovery leaves exactly the referenced files (13a's directory check).
5. **Data at least 4× the memory budget (P1 exit criterion 2, row-primary part).** On `StdVfs`
   in a real directory, with `memory_budget = 64 MiB`: a load reaches at least 256 MiB of live
   encoded row data on disk, a 5-minute mixed workload follows (single-row updates, inserts,
   deletes, point reads by key and by `RowId`, key ranges of 100, `RowId` scans), then a reopen
   and a full verification. Live heap (counting allocator) stays at or below `memory_budget +
   64 MiB` at every 1-second sample; every read returns the expected row (digest check, below).
6. **No I/O in the commit section but the WAL** (asserted in every debug test run by the
   checking `Vfs` wrapper), and **the lock-hold invariant**: `tests/work_bound.rs` with LSM
   tables asserts `max_work ≤ 1 024` for every class but `Commit`, including the new `Lsm`
   class, and that every commit-section step of the LSM (freeze, memtable run-merge install)
   stays within its bound.
7. **Loom models** of the new publication protocols pass, each with its must-fail check done
   once by hand.
8. **Latency run with LSM tables** (`nexdb-experiment latency --storage lsm`, the L1 workload,
   `SimVfs`, 60 s, three runs): p99.9 hold ≤ 1 ms for every class but `Commit`; single-row
   `commit()` p99 ≤ 5 ms; and the `Commit` hold maxima attributed with the run's own evidence
   (commit-section anatomy, below) and fixed if their cause is engine or `SimVfs` code.
9. **Measurements recorded** in `docs/experiments/phase-13-results.md`: point reads by key and by
   `RowId`, `RowId` ranges and key ranges, LSM against the reference authority (ADR 0014's
   consequence), with read amplification (blocks read per lookup), Bloom false-positive rate,
   cache hit rate, write amplification (bytes written to runs per byte of WAL), and stall time.
10. **No regression (P1 exit criterion 8):** with `RowStorage::Lsm` as the default, every
    existing test passes in what it asserts (tests that assert reference-specific physical
    counters pin `RowStorage::Reference`, listed in the implementation notes), the 10-minute
    correctness run shows 0 divergences, and a P0 database opens and is converted to LSM tables.

## Scope

**In:** the `nexdb-lsm` crate (key encoding, run format, Bloom filter with an in-house XXH64,
block cache, key log, levels, read paths, flush and compaction); delta-log read additions in
`nexdb-column`; `LsmAuthority` in `nexdb-txn` with its root, writer, freeze, flush-as-checkpoint,
retained and live bytes; fallible authority reads; storage tasks, write stalls, the flushing
rule; conversion of full-state components at open; `RowStorage` and `LsmConfig`; the checking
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
- Group commit (off), direct I/O and `mmap` (ADR 0018: buffered I/O only).
- Multiple partitions (partition 0 only, RFC section 7).
- Converting an LSM table back to a full-state component (open with `RowStorage::Reference` of a
  database with LSM tables fails with `Unsupported`).

## References studied

- LevelDB `doc/table_format.md`, `table/block_builder.cc`, `table/format.cc` (blocks with a
  trailer CRC, index of last keys, footer with handles and a magic): the run layout, without
  restart points and compression.
- LevelDB `util/bloom.cc` (double hashing, `k = bits_per_key × ln 2`, `k` stored in the
  filter): the Bloom filter; NexDB keeps one filter per run, not per 2 KiB of data.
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
| Key encoding, XXH64, Bloom filter | `nexdb-lsm`: `key.rs`, `hash.rs`, `bloom.rs` | in-house, persisted formats |
| Run writer and reader, `RunHandle` | `nexdb-lsm`: `run.rs` | format below; per-block CRC |
| Block cache | `nexdb-lsm`: `cache.rs` | data blocks only |
| Key log (memtable of the key tree) | `nexdb-lsm`: `keylog.rs` | the delta log's discipline for byte keys |
| Row memtable | `nexdb-column` delta log (Phase 11) + read additions in `view.rs` | `DeltaWriter` over an empty segment projecting every column |
| Levels, `Version`, read and merge iterators | `nexdb-lsm`: `version.rs`, `iter.rs` | |
| Flush and compaction (planning, steps, GC rules) | `nexdb-lsm`: `flush.rs`, `compact.rs` | pure: files in, files out |
| `LsmAuthority` (root, writer, freeze, durability, retained bytes) | `nexdb-txn`: `lsm.rs` | implements `Authority` |
| Storage tasks, stalls, checking `Vfs` | `nexdb-txn`: `storage.rs`, `checked_vfs.rs` | |

`nexdb-lsm` depends on `nexdb-core`, `nexdb-log` (`Vfs`, codec, `FileId`/`FileRef`/envelope,
`RetireQueue`) and `nexdb-column` (delta log). It knows no transactions, locks or pins: it reads
immutable files and memtable roots and writes files; the authority in `nexdb-txn` owns
publication and horizons.

Each table has two **trees** in one authority component: the **row tree** (`RowId → row image`,
versioned) and the **key tree** (`primary key → RowId`, versioned; ADR 0014). Both have a memtable
and levels L0–L6; they are frozen, flushed and published together, and compacted independently.

### Entries and key encoding

An entry is `(key bytes, commit_ts) → value`, where the value is a **put** or a **tombstone**.
Entries sort by key ascending, then `commit_ts` **descending** (newest first), so "the newest
entry of `k` at or below `T`" is the first entry at or after the position `(k, T)`.

| Tree | Key bytes | Put value | Written at |
| --- | --- | --- | --- |
| row | `RowId.sequence` as 8 bytes big-endian (partition 0 only) | the row (`put_row` encoding) | every put and delete |
| key | the primary key, order-preserving (below) | `RowId.sequence` (u64 LE) | insert (put), delete (tombstone, with the key from `Applied::prev`); not at updates (the key is unchanged, `PrimaryKeyChanged` forbids otherwise) |

**Primary-key encoding** (`nexdb_lsm::key::encode_pk`; one table has one PK type, so no type tag
is needed): `Int64` → 8 bytes big-endian of `(v as u64) ^ (1 << 63)`; `Bool` → one byte 0 or 1;
`Text` → its UTF-8 bytes (byte order is code-point order, which is `Value`'s text order, ADR
0010). Byte comparison of encodings equals `Value` comparison (proptest). PK values are not
`NULL` (ADR 0010 schema rule).

### Memtable (ADR 0016 structures, single writer)

```rust
// nexdb-txn::lsm
struct MemWriter {
    rows: nexdb_column::DeltaWriter,     // over Segment::build(no rows, t0 = 0, table types), all columns
    keys: nexdb_lsm::KeyLogWriter,       // (encoded key, ts, Option<seq>)
    first_ts: Option<Timestamp>,         // oldest entry (age rule)
}
#[derive(Clone)]
pub(crate) struct MemRoot { rows: DeltaRoot, keys: KeyLogRoot, bytes: usize, first_ts: Option<Timestamp> }
pub(crate) struct Frozen { mem: MemRoot, freeze_ts: Timestamp, next_sequence: u64, live_bytes: u64, token: u64 }
/// What a reader loads (one root cell clone per call or chunk).
pub(crate) struct LsmRoot {
    mem: MemRoot,
    frozen: Arc<[Arc<Frozen>]>,          // newest first; at most `max_frozen` (2) per table
    version: Arc<nexdb_lsm::Version>,    // rows and keys levels of `Arc<RunHandle>`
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
  per memtable). Additions in `nexdb-column` (`view.rs`), each a read of the published root:
  - `newest_at(seq, ts) -> Option<(Timestamp, Option<u32>)>`: the newest entry of `seq` with
    `ts ≤ T`: `None` = no entry, `Some((t, None))` = tombstone, `Some((t, Some(e)))` = entry `e`
    (the tri-state an LSM needs: a tombstone stops the search in older sources);
  - `values(entry) -> Vec<Value>` (all columns; a `Row` is built from it);
  - `versions_of(seq) -> Vec<(Timestamp, Option<u32>)>` newest first (`retained_values`);
  - `cursor(after: Option<u64>) -> DeltaCursor`: entries in `(seq asc, ts desc)` order from
    after `after` (a k-way merge of the runs and the sorted copy of the tail, as `merge_scan`
    reads them);
  - `heap_bytes() -> usize` (chunks, arenas, runs, tail; counted against the write buffer).
- **The key memtable** (`KeyLogWriter`/`KeyLogRoot`, `nexdb-lsm::keylog`) applies the same
  discipline to byte keys: set-once chunks of `(Arc<[u8]>, ts, owner: u64 | TOMBSTONE)` (the
  `SetOnce` and `Arena` types of `nexdb-column` made public), runs sorted by `(key, ts desc)` and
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
- **Apply cannot fail** on valid input (ADR 0013); a panic poisons the engine (ADR 0016: the
  memtable is part of the authority).
- **Freeze** (commit section only: in apply, or in a commit-section step of the storage task or
  of a checkpoint capture): replace `rows` and `keys` by empty writers; `Frozen { mem: final
  roots, freeze_ts: F, next_sequence: durable meta's value at F, live_bytes: at F, token }` where
  `F` is the authority's `applied_through` (every commit `≤ F` of this table is in this or an
  older memtable); publish `LsmRoot { mem: empty, frozen: [new] ++ current.frozen, version }`
  under `install`. O(frozen) ≤ 2.
- **Memtable run merges** (the delta log's and key log's tiered merges) are computed by the
  storage task outside every lock and installed by a commit-section step with maintenance
  priority (Phase 11's run-merge install: O(runs)), then the root is published as in apply.

### Run file (`<id>.run`)

All integers little-endian. A run holds entries of one tree of one table, sorted as above.

| Region | Layout |
| --- | --- |
| Header (24 bytes) | 13a envelope (`NXRUN\0\0\x01`, `file_id: u64`) \| `tree: u8` (1 row, 2 key) \| 3 bytes 0 \| `table: u32` |
| Data blocks | consecutive; target size `block_bytes` (4 KiB) of encoded entries; a block holds at least one entry (a larger entry forms its own block); all versions of a key may span blocks |
| Index block | `count: u32` (= blocks) then per block: `last_key: u32 len + bytes` \| `last_ts: u64` \| `offset: u64` \| `len: u32` (block length including its trailer) |
| Filter block | `k: u8` \| `bits: u64` (a multiple of 64, ≥ 64) \| `bits / 64` words `u64` |
| Properties block | `entries: u64` \| `distinct_keys: u64` \| `tombstones: u64` \| `shadowed: u64` (entries with a newer entry of the same key in this run) \| `max_shadow_ts: u64` (largest `ts` of an entry that shadows one) \| `min_ts: u64` \| `max_ts: u64` \| `min_key`, `max_key` (u32 len + bytes) \| `data_bytes: u64` (sum of encoded values) \| `schema_columns: u32` (column slots of the `TableDef` the rows were encoded with, ADR 0020's schema version) \| `origin: u8` (1 flush, 2 compaction, 3 conversion) |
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

- `get_by_key`: the key tree gives `seq` visible at `T`; the row tree read at the same `T` must
  find a put (both trees receive every commit in the same apply and are published in one root);
  a miss is an engine bug (debug assertion; release: `StorageCorrupted` naming the table and key).
- `scan_chunk(ts, after, max)`: one root load; a merging iterator over every source positioned
  after `after`, in `(key, ts desc)` order; per key, the first entry with `ts ≤ T` decides (by the
  invariant it is the newest across sources); visits at most `max` keys (live or not), returns
  the visible puts, `resume_after` = the last key visited, `None` at the end. Work: keys visited.
  Consistency across chunks is Phase 10's argument (the reader's pin keeps `T ≥` the version
  horizon; nothing at or below `T` that is visible is ever dropped; each chunk may load a newer
  root).
- `scan_key_range(ts, range)`: the key tree's merging iterator over `[encode(start), encode(end)]`,
  newest `≤ T` per key, puts only, then one row-tree point read per key (ADR 0014: primary-key
  ranges are a key-tree scan plus a lookup per row); chunked by the authority's batch for memory.
- `retained_values(horizon, column, rows, max)`: per row, `versions_of` across sources (the
  version visible at `horizon` and every newer one), the column's distinct values, `settled`;
  work = versions walked (Phase 10 rule, prefix within `max`, a chain longer than `WORK_BOUND`
  not walked).
- **No lock is held while reading** except the root cell for one clone and a cache shard for a
  lookup; reads run outside the commit section (asserted, Phase 10) and do I/O.

### Block cache

`nexdb_lsm::BlockCache`: 16 shards, each a `Mutex<Shard>` with `HashMap<(FileId, u64), (Arc<Block>,
u64 tick)>` and a `BTreeMap<u64, (FileId, u64)>` for LRU order; capacity in bytes (`charge` =
encoded block length × 2, an estimate of the decoded size, measured against real allocations in
a unit test within ±50 %), split evenly across shards. `get` and `insert` hold a shard for
O(log n); eviction drops the cache's `Arc` (a reader holding the block keeps it). Only data blocks
are cached; index, filter and properties are pinned in their `RunHandle`. A file's blocks are
evicted when its handle drops (`evict_file`, O(blocks of the file) spread over shard holds of at
most N entries). The commit section never takes a shard lock (it does not read), so the cache is
outside ADR 0019's invariant; it reports hits, misses, evictions and bytes.

### Flush (the table component's checkpoint; ADR 0014: "a memtable flush is a checkpoint")

Storage task (or a checkpoint, or replay), outside the commit section, holding the table's
`flush` mutex:

1. Take the oldest `Frozen` `f` of the current root (flushes run oldest first).
2. `H = min(version_horizon, f.freeze_ts)` (the engine's published version horizon, Acquire).
3. Write at most two runs (rows, keys; a tree with no entries in `f` writes none) from
   `f.mem`'s cursors in `(key, ts desc)` order, applying the **memtable drop rule**: for each key,
   keep every entry with `ts > H` and the newest entry with `ts ≤ H`; drop older ones. Tombstones
   are kept (older entries of the key may be in runs). Steps of at most one block (≤ 1 024 entries
   and ≤ `block_bytes`); between steps the task yields. Ids from `ComponentFiles::allocate`.
   `sync()` each run, `sync_dir`.
4. **Install** (manifest mutex): `next = current` with this table's LSM entry edited: the new runs
   at the front of L0, `replay_from = max(replay_from, f.freeze_ts)`, `next_sequence = max(..,
   f.next_sequence)`, `live_bytes = f.live_bytes`; `install(next)`; then, still under the manifest
   mutex: lock `install`, publish `LsmRoot { mem: current.mem, frozen: current.frozen − f, version:
   current.version + L0 runs }`, unlock; notify `storage_progress` (stalled committers).
5. On an error in 3 or 4: retire the outputs; `f` stays frozen; the attempt is counted and retried
   with backoff (`rebuild_backoff` doubling, clock seam).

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
- **Trivial move:** a single input run with no overlap in the output level, `shadowed = 0` and
  `tombstones = 0` moves by a manifest edit only (no rewrite).
- **GC compaction** (when no score ≥ 1): a run in a level ≥ 1 with `(shadowed + tombstones) ≥
  entries / 4` and `max_shadow_ts ≤ H` (resp. `max_ts ≤ H` for tombstones) is rewritten into the
  same level (its outputs cover a subset of its key range), so old versions of keys that are no
  longer pushed down are reclaimed.
- **Merge** of the inputs in `(key, ts desc)` order with the **compaction drop rule** (ADR 0014;
  LevelDB's against `smallest_snapshot`), `H` = the version horizon read once at compaction
  start (monotonic, so every snapshot that can still read is at or above it; no pin is needed:
  the inputs are immutable files): for each key keep every entry with `ts > H` and the newest
  entry with `ts ≤ H`, unless that one is a tombstone and the key is at its **base level** (no run
  in a level below the output level has `min_key ≤ k ≤ max_key`), in which case it is dropped too;
  drop every older entry. Inputs in levels above the output level and memtables hold only newer
  entries (source order invariant), so they need no check.
- **Outputs** are split when the current output reaches `run_target_bytes`, only between two
  keys. Each step processes at most one output block (≤ 1 024 entries); the compaction's state
  (input cursors, current writer, outputs so far) lives in the storage task between steps; a
  `cancel` flag (engine drop, a stale base detected early) is checked per step.
- **Install** (manifest mutex): if every input run is still in the current entry (by `FileId`),
  `next` = the entry with the inputs removed and the outputs inserted in the output level (key
  order); `install(next)`; then publish the new `Version` in the root under `install` (O(runs),
  reported as `Lsm` work, at most N runs asserted). Else (stale: a concurrent compaction of the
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
  horizon (ADR 0013). During replay `[replay_from, applied]`; after `end_replay`, `[visible,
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
- **Retained bytes** (ADR 0017 amendment 3, the Phase 10 definition applied to this component):
  `Σ prev.len` over the updates and deletes committed in `(Hv, Hc]`. The superseded length comes
  from `Applied::prev` (13a), not from reading the old version in the commit section. Stored in a
  **bucketed prefix log** (`RetainedLog { entries: VecDeque<(Timestamp, u64 cum)>, popped_cum,
  shift }`): an update at `t` adds to the last entry if `t >> shift` equals its bucket, else pushes
  `(t, last_cum + len)`; when the log reaches `RETAINED_CAP` (65 536) entries, `shift += 1` for
  new entries. `cum_at(x)` = cum of the last entry with `ts ≤ x` (binary search), else
  `popped_cum`. Exact while no bucket holds two timestamps (always below the cap in tests);
  above it the error is at most one bucket's bytes per horizon (an undercount). Memory ≤ 1 MiB per
  table. After recovery the log is empty (both horizons equal `visible_ts`). The log's mutex is
  taken by the commit section (one push) and by GC (`prune`: at most `max` pops;
  `retained_bytes`: two binary searches), so it is an ADR 0019 subject, timed as `Authority`, with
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

- `component()`: the last installed LSM entry (kept by `installed`).
- `begin_checkpoint(C, next_sequence)` (commit section): if the active memtable is non-empty,
  freeze it at `C` (`= applied`); `dirty = frozen list non-empty`.
- `write_checkpoint(ticket, ..)`: under the `flush` mutex, flush every frozen memtable with
  `freeze_ts ≤ ticket.ts`, oldest first (each with its own install, as the storage task's);
  returns `RaiseReplayFrom { ts: C, next_sequence }`. Freezes after the capture have `freeze_ts >
  C` and stay frozen. The checkpoint's single install then raises the entry to `C` (13a step 5).
  A clean LSM table is carried the same way.
- **Open** (`new_authority` at recovery): an LSM entry → `RunHandle::open` for every run, a
  `Version` from the levels (invariant checked), empty memtables, `applied = lower = replay_from`,
  `next_sequence` and `live_bytes` from the entry.
- **Replay** (13a's `ReplayTarget`): validation reads (`get`/`key_owner` at `ts − 1`) return the
  `prev` used by apply; apply as in the commit section; a memtable that reaches `memtable_bytes`
  during replay is frozen and **flushed inline** (each flush installs a manifest; memory stays
  bounded during long replays).
- **Conversion** (`RowStorage::Lsm`, full-state entry at open): stream the `.tbl` rows (RowId
  order) into row-tree runs of the bottom level (L6), split at `run_target_bytes`; collect
  `(encoded key, ts = the row's commit_ts, seq)` into sorted chunks of at most `write_buffer_bytes
  / 2`, each written as a temporary key run, then k-way merged into bottom-level key runs (the
  temporary runs retired). The entry becomes an LSM entry with the full-state entry's
  `replay_from` and `next_sequence`; conversion forces recovery's re-persist (the install of the
  converted entry). A crash before it leaves the full-state entry in force; the runs are orphans.
- `RowStorage::Reference` with an LSM entry at open → `Error::Unsupported { message: "table
  <name> is stored as an LSM tree" }`.

### Fallible reads and errors

Authority read methods return `Result` (13b item 1; the reference and columnar test authorities
never fail): `get`, `get_by_key`, `key_owner`, `scan_chunk`, `scan` (provided), `scan_key_range`,
`retained_values`, `latest` (provided). Callers propagate: `Txn` reads return the error after the
read guard's leave check (an excluded pin still reports `SnapshotTooOld` first); representation
builds count an error as a failed attempt (Phase 11 backoff); an index prune pass ends at an error
(retried next pass); the checkpoint source returns it (the checkpoint fails, nothing installed).
A read error never poisons the engine. New `nexdb_core::Error` variants:

- `StorageCorrupted { file: String, offset: u64, reason: String }`: a run block or meta region
  that fails its CRC or decode, or a key-tree entry without its row. Permanent: the same read fails
  again; a compaction that meets it stops for that tree (`LsmStats::corrupt_trees`) so it never
  rewrites around it.
- `WriteStalled { table: TableId, reason: String }`: a commit waited `stall_timeout` for a stall to
  clear (below). Nothing was written; the transaction may be retried.

### Storage tasks, stalls and the flushing rule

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
  frames) — ADR 0018's "checkpoint frequency follows WAL volume". Caller-driven `checkpoint()`
  stays.
- **The flushing rule** (ADR 0017, deferred by Phase 10 to here): in-memory parts retained for old
  pins are flushed and released. For this authority, memtables never grow because of pins (they are
  bounded by `memtable_bytes` and flushed with every version a pin needs, which the pin then reads
  from runs), and the age rule flushes a memtable at most 60 s after its first entry, so no
  in-memory part outlives 60 s plus a flush, pins or not. Old roots are released when the reader's
  call returns (Phase 11: no `Txn` caches roots).
- **Write stall** (LevelDB's `MakeRoomForWrite`): before `Txn::commit` takes the commit mutex (as
  the maintenance-priority wait), a transaction that writes an LSM table waits while that table
  has `max_frozen` (2) frozen memtables, or `l0_stop` (12) L0 runs in either tree, or the total
  memtable bytes of all tables exceed `write_buffer_bytes`; it waits on `storage_progress`
  (notified by every flush and compaction install) up to `stall_timeout` (60 s, clock seam), then
  fails with `WriteStalled`. Without an executor the committer **helps**: it runs the table's
  storage steps itself until the stall clears. The total-bytes rule makes the storage task freeze
  the largest active memtable (commit-section step) when the total exceeds `write_buffer_bytes /
  2`. Stall time is counted (`LsmStats::stall_nanos`, histogram).

### Memory budget

`LsmConfig::memory_budget` (default 256 MiB) is split: `write_buffer_bytes` = 1/4 (all
memtables, active and frozen, of every LSM table), block cache = 1/2, run metadata (pinned index,
filter, properties) = 1/4, reported (`LsmStats::metadata_bytes`) and not enforced in 13b (about
1.3 B per key for the filter and 0.8 % of the data for the index at the defaults; a metric, and a
finding if it exceeds its share in the 4× run). `memtable_bytes` = `min(16 MiB, write_buffer_bytes
/ 4)`. Not counted: derived representations (in memory until Phase 14), the recent-change table,
the registry, the catalog and transient I/O buffers, which the 4× run's 64 MiB allowance covers
(it runs without representations).

### Concurrency

**Lock order (complete, 13b):** checkpoint-run mutex → commit mutex (capture) → store lock →
authority lock (`LsmShared::writer`) → `LsmShared::install` → root cell (leaf);
checkpoint-run mutex → table `flush` mutex (one at a time) → manifest mutex → `install` → root
cell; storage task: `flush` mutex → manifest mutex (as above); compaction install: manifest mutex
→ `install` → root cell; maintenance-priority commit-section steps (freeze by age or budget,
memtable run-merge install): commit mutex → writer → `install`. Leaves: root cells, cache shards,
retire queue. Nothing that holds the manifest mutex or a `flush` mutex takes the commit mutex; the
commit section takes `install` only for O(frozen) work.

**What the commit section does for an LSM table:** memtable appends, a seal of ≤ N entries, at
most one freeze (O(frozen ≤ 2)), one root publication (O(1)) — **no I/O and no reads**. Enforced in
debug test builds by `CheckedVfs` (`nexdb-txn::checked_vfs`), which wraps the engine's `Vfs` and
panics on any operation inside the commit section (Phase 10's thread-local flag) on a file whose
name does not start with `wal-` (the WAL append, sync and rollover are the commit section's only
I/O by design; ADR 0003). Release builds count such operations in `LsmStats::section_io`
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

### Phase 11 open items

- **`Commit` hold maxima of 15–38 ms** (every mode, the control included, unattributed). The
  commit guard gains an **anatomy** of the longest hold in each measurement window: the durations of
  `validate_and_assign`, the WAL append, the WAL sync, the authority apply, the synchronous apply,
  the subscription push and the publication (clock reads as measurement, lock statistics on only).
  Leading hypothesis to test first, with a control run: `SimVfs` keeps each file in one `Vec<u8>`
  (`current` and `durable`), so appending to a 64 MiB WAL segment reallocates and copies up to
  32 MiB inside the WAL append, and a sync extends `durable` the same way; if the anatomy puts the
  maxima in the append or sync and a run with 1 MiB segments removes them, `SimVfs` stores file
  contents in fixed 64 KiB pages (no whole-file copies), a `nexdb-log` change made in item 8. Other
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
  in `nexdb-lsm::hash` and tested against the specification's vectors.
- **Bloom filter:** `bloomfilter` hashes with randomly keyed SipHash (not persistable);
  `fastbloom` does not specify a stable serialized format. The filter is about 150 lines.
- **Cache:** `lru`/`moka` would work, but the cache needs byte charges, file eviction and loom-free
  simplicity more than throughput; about 200 lines in-house, `std::sync::Mutex` only.
- **Streaming CRC:** the existing `crc32c` crate's `crc32c_append`.

### ADR amendments on acceptance

ADR 0014 is accepted with these clarifications (recorded in its `Amendments` section in the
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
9. **The flushing rule** of ADR 0017 is met by size- and age-based flushes (60 s).
10. **The reference authority** stays an engine configuration and the oracle; full-state tables
    are converted to LSM tables at open; the reverse is unsupported.
11. **No I/O but the WAL in the commit section**, asserted by a checking `Vfs` in debug test builds.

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
| Crash at every operation of: a flush; a compaction (merge, trivial move, GC); a checkpoint with frozen memtables and one clean table; a recovery that flushes inline; a converting open; a lease extension under compaction (`SimVfs`, tiny settings); then a second recovery and the directory check | crash | 4 |
| Crash loop `--storage lsm` (20 iterations; memtable 4 KiB, run target 16 KiB, L0 trigger 2), with the shadow validator, the interleaving hook (commits and GC between checkpoint chunks and between flush and compaction steps) and, after every install, the content check: the installed runs alone (no memtable) read at the entry's `replay_from` equal the validator's state there (the validator keeps per-row version chains in this harness, `ShadowValidator::state_at`) | crash | 3 |
| Process-kill test with LSM tables (tiny settings so flushes and compactions run constantly), 20 iterations | crash | 3 |
| Read errors: a block corrupted on disk → `get` returns `StorageCorrupted`, the engine is not poisoned, other tables answer, the tree's compaction stops (`corrupt_trees`); a build reading it backs off | integration | 4 |
| Write stall: a storage task held (manual executor) → commits wait, `WriteStalled` after `stall_timeout` (`SimClock`); without an executor the committer helps and the commit succeeds | integration | 5, 6 |
| Age rule: a memtable with one entry is frozen and flushed after 60 s (`SimClock`), so its WAL is released | integration | 3 |
| `CheckedVfs`: a test-only hook that reads a run in the commit section panics in debug builds; every other test runs with the wrapper | unit + all | 6 |
| Work bound with LSM tables (flushes, compactions, run merges, a checkpoint, reopen): `max_work ≤ 1 024` for every class but `Commit`; `Lsm` install work ≤ N; freezes O(frozen) | CI | 6 |
| Loom models 1–4 | loom | 7 |
| Conversion: a P0 fixture and a 13a full-state database open as LSM tables; state equal; crash at every operation of the converting open | integration + crash | 4, 10 |
| Larger than memory (`nexdb-experiment larger-than-memory --dir <dir> --budget 64MiB`): rows are a deterministic function of `(key, version)`, so the expected row of every read is recomputed (a 16-byte digest per key in a file outside the database for deletions and versions, streamed, not in memory); heap sampled every second; reopen and full verification | manual + nightly | 5 |
| Latency run `--storage lsm` (three runs, commit anatomy) | manual + nightly | 8 |
| LSM vs reference reads (`nexdb-experiment lsm-reads`): point by key and by `RowId`, `RowId` ranges of 100 and 10 000, key ranges of 100, warm and cold cache | manual | 9 |
| Existing suites with `RowStorage::Lsm` default; correctness run (10 min) | existing | 10 |

The 4× run does not use the shadow validator (its `DurableState` would hold the whole table in
memory); its row-level checking is replaced by the digest check and by recovery's validation at
the reopen. Every other harness keeps the validator (Phase 10 rule).

## Open questions

None. Decided by agent judgment (P1 delegated by the user, 2026-11-02):

1. **New crate `nexdb-lsm`** for files, trees and compaction, free of transactions and locks; the
   authority adapter in `nexdb-txn`.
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
14. **`RowStorage::Lsm` default**, the reference kept as configuration and oracle; conversion at
    open one way only.
15. **`Vfs::open_read`** for shared read handles, and deferred file deletion through the retire
    queue (no reliance on unlink semantics).
16. **`CheckedVfs`** to make "no I/O but the WAL in the commit section" a tested invariant.
17. **The 4× run verifies by recomputation** instead of the shadow validator.
18. **Phase 11 open items:** the `Commit` maxima get an anatomy and a `SimVfs` hypothesis test in
    this phase; the forced registration tail stays (projections; Phase 14).

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer
`Work-Item: phase-13b/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Fallible authority reads (`Result` on every read method and caller: `txn.rs`, `authority.rs`, `reference.rs`, `columnar.rs`, `handover.rs`, `index.rs`, `projection.rs`, `lib.rs`, query crate adapters), `Error::StorageCorrupted`, `Error::WriteStalled` in `nexdb-core` | Existing tests pass; a test authority that fails a read surfaces the error through `Txn`, a build and an index prune without poisoning | 13a/6 | Pending | |
| 2 | `nexdb-lsm` crate: `key.rs`, `hash.rs` (XXH64), `bloom.rs`, `run.rs` (writer, reader, `RunHandle` with pinned meta), `Vfs::open_read` on both `Vfs` implementations with the contract test (`nexdb-log` `vfs.rs`, `sim.rs`, `tests/vfs_contract.rs`) | Key, hash, Bloom and run-format rows of the test plan | 13a/1 | Pending | |
| 3 | `nexdb-lsm` `cache.rs` (block cache) and `keylog.rs`; `nexdb-column` delta-log additions (`newest_at`, `values`, `versions_of`, `cursor`, `heap_bytes`; `SetOnce`/`Arena` public) | Cache, delta-log and key-log rows | 13a/1 | Pending | |
| 4 | `nexdb-lsm` `version.rs`, `iter.rs`, `flush.rs`, `compact.rs`: levels, source order checks, point and merge iterators, flush writer with the memtable drop rule, compaction picking, trivial move, GC compaction, stepped merge with the drop rule, output splitting | Tree-level proptest | 2, 3 | Pending | |
| 5 | `LsmAuthority` (`nexdb-txn/src/lsm.rs`): root, writer, `install` mutex, freeze, apply, reads, retained log, live bytes, durability methods, open from an entry, replay with inline flushes, conversion; `RowStorage`, `LsmConfig`, `LockClass::Lsm`; `new_authority` | Authority-equivalence proptest; conversion test | 1, 4 | Pending | |
| 6 | Storage and checkpoint tasks (`storage.rs`): steps, memtable run-merge installs, age and budget freezes, write stall with help and timeout, `maintain_storage`; `Durable::appended_bytes`; `CheckedVfs`; loom models 1–4 | Stall, age-rule, `CheckedVfs` and loom rows; exit criteria 6, 7 | 5 | Pending | |
| 7 | Test campaign: differential suites with `RowStorage::Lsm` and LSM-vs-reference engines, crash-at-every-op scenarios, crash loop `--storage lsm` with `ShadowValidator::state_at` and install content checks, process-kill with LSM, read-error and work-bound tests, default switched to `RowStorage::Lsm` (tests pinned to the reference listed in the notes), correctness run | Exit criteria 1, 3, 4, 6, 10 | 6 | Pending | |
| 8 | Measurements: `larger-than-memory`, `lsm-reads`, latency run `--storage lsm` with the commit anatomy (and the `SimVfs` paging fix if the hypothesis holds), write and read amplification; `docs/experiments/phase-13-results.md` | Exit criteria 5, 8, 9 | 7 | Pending | |

**Parallelism.** Items 2 and 3 touch disjoint files (2: `nexdb-lsm` `key`/`hash`/`bloom`/`run`
and `nexdb-log` `vfs.rs`/`sim.rs`; 3: `nexdb-lsm` `cache`/`keylog` and `nexdb-column`) and need
only 13a item 1, so they can run beside 13a items 2–6. Item 1 touches only `nexdb-txn`,
`nexdb-core` and the query crate's adapters, so it can run beside items 2–4 once 13a is done.
Items 5–8 are sequential. Item 8's `SimVfs` change (if any) touches `nexdb-log/src/sim.rs`
after item 2's `open_read`.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| | | | |

## Retro

Filled in at phase close.
