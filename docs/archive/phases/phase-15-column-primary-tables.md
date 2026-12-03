# Phase 15 — Column-primary tables

- **Status:** Implemented (2026-11-14; approved 2026-11-13 by agent judgment after agent
  reviews 1 and 2; the user delegated the rest of P1 on 2026-11-13, decisions in
  [p1-decision-log.md](../p1-decision-log.md); results in
  [phase-15-results](../experiments/phase-15-results.md))
- **Plan section:** [`docs/p1-plan.md#phase-15--column-primary-tables`](../p1-plan.md)
- **ADRs:** 0015 (rewritten and accepted with this spec), 0014, 0013, 0016, 0018, 0020
- **Size:** L (the plan's XL assumed a second storage engine; see decision 1)

## Goal and exit criteria

A **column-primary table** is a table whose authoritative rows are stored column-wise on disk,
with inserts, updates and deletes, data larger than memory, crash safety and recovery equal to
the row-primary (LSM) table's, and a columnar read path that decodes only the columns a query
needs and skips value decoding by zone maps. P1 exit criteria 1 and 2 for column-primary
tables.

Every measured criterion carries an estimate made before implementation (13b retro); work
item 4 measures each once before the campaign, and a miss stops the phase for a spec amendment.

1. **Format.** The column block encoding round-trips (proptest over random entries of every
   data type, NULLs, tombstones, several versions of one sequence, 1 and `max_block_entries`
   entries, Text and Json values of 0 bytes and 64 KiB, low- and high-cardinality Text), and a
   decoded block re-encodes to the same bytes (canonical); every truncation and every single-bit
   flip of a column run is rejected naming the check (`StorageCorrupted`); every decode rule
   C1–C12 is violated once by a crafted run or block with valid CRCs and rejected naming the
   rule. Row runs (13b format) decode unchanged.
2. **Equivalence (P1 exit criterion 1).** The model differential suite passes with
   `RowStorage::Column` and tiny settings; on identical model histories a column table, an LSM
   table and a reference table answer every read alike (`get`, `get_by_key`, `scan_chunk`,
   `scan_key_range`, `retained_values`, across flushes, compactions, checkpoints and reopens);
   13b's authority-equivalence proptest passes for the column format. Because column and LSM
   tables share everything above the block, the **primary evidence** for the column format is
   the codec proptests (criterion 1) and the columnar-scan proptest: `column_scan` equals the
   projection of `scan` at random snapshots, column subsets, filters and chunk sizes, with the
   transaction overlay (updates moving rows into and out of the filter range, deletes,
   inserts), on column, LSM and reference tables. The query differential (`rizzdb-query`) runs
   every query on column tables through the row path, the table-columns path and, where
   present, a projection, with equal results.
3. **Crash safety.** A `SimVfs` crash at every operation of a flush, a merge compaction and a
   checkpoint of a column table, and of a recovery that replays and spills into one, recovers to
   the model; the crash loop `rizzdb-experiment crash --storage column --iterations 20` passes
   20/20 for each of seeds 1–10 (`release-checked`); the process-kill test passes 20/20 with a
   column table (debug and release).
4. **Data 4× the memory budget (P1 exit criterion 2 for column-primary tables).** The 13b 4×
   run with `--storage column` (`rizzdb-memory larger-than-memory --budget-mib 64 --seconds 300
   --storage column`, `StdVfs`, three seeds): live encoded row data ≥ 256 MiB, live heap ≤
   `memory_budget + 64 MiB` at every sample in every stage, every read checked against the
   digest; a fourth reader running columnar scans of `(k, ver)` with a filter `k` in a range of
   100 (a filter, not a seek: each scan merges the whole table), the next starting one second
   after the previous ended, each checked like the key-range reader, its duration and bytes
   read recorded; a verification stage that also scans `(k, ver)` columnarly with filters of
   65 536-key ranges. Reported: reader operations per second against the 13b LSM run.
   *Estimate:* heap as 13b's LSM run (67.7–67.8 MiB in the workload) plus the columnar scans:
   the memtables are the same `DeltaWriter`s, the block cache is bounded by the budget at the
   charge of decision 9; a columnar scan holds per source one raw block (≤ 16 KiB) and its
   decoded sections (≤ 1 024 × 33 B for two Int64 columns), at most 21 sources (1 active +
   `max_frozen` 2 + `l0_stop` 12 + 6 levels) ≈ 1 MiB, and its held root keeps up to 3 memtables
   (≤ 3 × 4 MiB at a 64 MiB budget) and retired runs' pinned metadata alive (≈ 15 MiB, the
   worst point); two concurrent scans ≈ 32 MiB at the worst point: ≈ 100 MiB, margin ≥ 28 MiB.
   A fourth-reader scan reads and checks ≥ 256 MiB of blocks and merges ≈ 1.2 M entries: ≈ 1–3 s.
   Point reads: the 4× table's rows (≈ 220 B) give ≈ 70 entries per 16 KiB block (13b: ≈ 18 per
   4 KiB block); a miss checks the whole block (CRC, UTF-8 over ≈ 14 KiB of `pad`, ≈ 10 µs) and
   decodes one row; per cached row the cache holds raw ≈ 234 B + a materialized row ≈ 300 B
   (charged in advance) + 40 B of per-entry arrays ≈ 575 B against ≈ 340 B in 13b, so ≈ 0.6× the
   rows fit; with the fourth reader's load, reader throughput ≈ 0.5–1× 13b's (reported, no
   target).
5. **Columnar reads.** A forced `AccessPath::Column` query on a column table without a
   covering projection is answered by the table-columns scan (no `Unavailable`), and the
   automatic planner uses it by the rules under "Planner"; zone maps: a filter that excludes
   every block of a run decodes no value of that run's blocks (`LsmStats::column_values_skipped`
   counts the slots). **Measured** (`rizzdb-experiment column-scan --rows 1000000`, the L1 table
   loaded, then flushed and compacted until no memtable and no level-0 run remain, each side's
   source count recorded; three runs): `SUM(value)`, `COUNT(*)` grouped by `category`, and
   `SUM(value) WHERE id < 100 000`, each on a column table through the table-columns path
   against the same data in an LSM table through the row path (each query run once untimed,
   then timed warm: the file system's pages resident, the block cache as the run leaves it). Target: column ≤ 0.5 × row for
   the two full aggregates. Also reported: run bytes on disk, column against row. *Estimate:*
   the LSM row path decodes every row (13b: 1–2 µs per row in full scans) ≈ 1–2 s; the columnar
   path decodes two value columns (≈ 10 ns per value), the sequence, ts and kind sections
   (≈ 10 ns per entry) and merges by sequence (≈ 50 ns per entry over ≤ 3 sources) ≈ 0.1–0.2 s;
   ratio ≈ 0.1–0.2. Bytes: an L1 row entry is ≈ 75 B (`key_len` 4, key 8, ts 8, kind 1,
   `value_len` 4, row ≈ 50 with a 50 % NULL Json payload); a column entry ≈ 22 B (sequence and ts
   FOR ≈ 4, `id` FOR ≈ 3, `category` dictionary ≈ 1, `value` FOR ≈ 3, payload ≈ 10 plain or
   dictionary, validity ≈ 1): ratio ≈ 0.3.
6. **Lock holds and latency.** The latency run with column tables (`rizzdb-experiment latency
   --seconds 60 --storage column`, three runs) keeps p99.9 hold ≤ 1 ms for every class but
   `Commit`, and single-row `commit()` p99 ≤ 5 ms; `tests/work_bound.rs` passes with a column
   table. *Estimate:* the commit path is the LSM's (memtable apply); flush and compaction run
   outside every lock: unchanged from 13b (single-row `commit()` p99 190–239 µs at K = 1–3).
7. **Write amplification.** The 13b item 9 run with column tables (`latency --seconds 600
   --storage column --l0-phase 1`): debt-inclusive ≤ 10 × WAL-only. *Estimate* (from 13b's K = 1
   row: WAL / logical 2.34, run bytes / WAL byte 3.58, compactions out of L0 158.7 MB, debt-
   inclusive 12.97 logical units = 5.55×): of the ≈ 207 MB of run bytes, ≈ 159 MB are L0 → L1
   merges, which rewrite the overlapped L1 of each tree; the row tree's 1 M-row L1 is ≈ 32 MiB
   (its target; the tree, ≈ 75 MB, spills to L2), the column tree is ≈ 22 MB and fits in L1, so
   its merges rewrite ≈ 0.65× as much; flushes (≈ 30 MB) shrink ≈ 0.3×; the key tree (≈ 20 % of
   the run bytes, an estimate: its entries are ≈ 30 B against the row tree's 75 B) is unchanged.
   Run bytes ≈ 0.2 × 207 + 0.8 × (0.65 × 159 + 0.3 × 30) ≈ 41 + 90 ≈ 131 MB ≈ 2.27 per WAL byte
   (13b: 3.58), i.e. 5.31 logical units (13b: 8.38; K = 1 has no separate file term, 10.71 =
   2.34 + 8.38); the debt step scales by the same 0.63: 2.26 × 0.63 ≈ 1.43 units. Debt-inclusive ≈
   (2.34 + 5.31 + 1.43) / 2.34 ≈ **3.9×** ± 1× (the split of 13b's run bytes between the trees
   was not measured; item 4 reports it), against 5.55×.
8. **Representations on column tables.** Projections and indexes of column tables persist and
   load as on LSM tables (Phase 14 criterion 3 at small scale: `builds` 0 across a reopen,
   forced queries at once).
9. **No regression.** Every existing test passes in what it asserts (a test that asserts
   `TableStorage::Lsm` asserts `is_lsm()` where a column table may stand in), also with
   `RIZZDB_LSM_TINY=1`; the storage-parametrized suites (listed under "Storage selection") run
   with `Column` too; databases mixing reference, LSM and column tables pass the differential
   and the recovery matrix; a Phase 14 database opens unchanged; the CI job `storage-column`
   runs the workspace suite with `RIZZDB_STORAGE=column` (new tables of `EngineConfig::default()`
   column-primary).

## Scope

**In:** the column block encoding of row-tree runs; the run header's format byte and the zone
block named by the footer's reserved bytes; `TableStorage::Column` (catalog tag 3);
`RowStorage::Column` and `EngineConfig::column_primary_tables`; the LSM authority writing and
reading column runs for column tables; `Authority::column_scan` with a default over
`scan_chunk` and the LSM's columnar merge; zone-map value skipping; the planner's table-columns
path; harness switches (`--storage column` for the crash loop, latency, write amplification and
the 4× run; process kill); `RIZZDB_STORAGE` for the CI job; measurements.

**Out (recorded for Phase 17 or P2):** segment-scale column files (row groups of 100 k rows or
more), timestamped delete bitmaps, a row locator and segment generations as ADR-0015 first
proposed them (decision 1); paging of projections and indexes (the Phase 14 narrowing expected
it "with or after Phase 15's segment reader"; decision 1 builds no segment reader, so it moves
to P2, recorded in `p1-plan.md`); compression beyond FOR, dictionaries and bit-packing; I/O
skipping by zone maps (they save decode CPU only, never reads: a block still takes part in the
merge); vectorized filters inside blocks; a columnar key tree; Json zone maps (the planner never
pushes down Json, `rizzdb-query/src/plan.rs:184`).

## References studied

- **DuckDB** (`refs/duckdb`, shallow sparse clone of `src/storage/table` on 2026-11-13):
  `storage_info.hpp:23` fixes row groups at 122 880 rows (`DEFAULT_ROW_GROUP_SIZE`), each with
  per-column segments and statistics; `row_group.cpp:735` `RowGroup::CheckZonemap` prunes a
  whole row group when a filter excludes its statistics, and `:807`/`:890`
  (`CheckZonemapSegments`) prune segment ranges inside it. Versions live **in place** per row
  (`row_version_manager.hpp:23`: `RowVersionManager::WriteRows`, `CommitWrite`), so a pruned
  range hides nothing older. We borrow per-column zone maps and "statistics decide whether to
  decode"; we cannot borrow whole-range pruning, because in an LSM a newer version of a row may
  live in another run than the older version it hides (the columnar scan's step 4).
- **TiFlash DeltaMerge** (listed in `docs/references.md` for Phase 7c; not re-read for this
  phase): a stable columnar layer plus a delta, merged by key and version. The shape of our
  design (sorted columnar runs plus a delta merged by `(RowId, ts)`).
- **Our own 13b and 14 code:** the run file (`rizzdb-lsm/src/run.rs`: header `run.rs:8`, entry
  blocks, index, Bloom filter, properties, the 64-byte footer with reserved bytes 24–28 checked
  zero at `run.rs:321`), the block cache of decoded blocks (`rizzdb-lsm/src/cache.rs`), the
  validity and canonical-encoding ideas of `rizzdb-column` (the Phase 14 segment file's canonical
  encoding rules S11), the merge cursor (`rizzdb-lsm/src/iter.rs`), the row overlay
  (`rizzdb-txn/src/txn.rs:142`).

## Design

### Overview

A column table is an LSM table (ADR-0014, Phase 13b) whose **row-tree runs store their data
blocks column-wise** (a PAX layout: the entries of a block grouped by column). Everything above
the block is the LSM's: the memtable is the Phase 11 `DeltaWriter`; freezes, flushes, the
leveled compaction, rule A, the help path, the storage task, checkpoints, the manifest entry
(kind 3), recovery and replay spills are unchanged; the key tree stays in the row format. The
run file differs in three places: a format byte in the header, the data block encoding, and a
zone block between the properties and the footer, whose length takes the footer's reserved
bytes.

Reads keep the row interface (`get`, `scan_chunk`, …): a column block decodes into the
`Block` the row tree uses, whose rows are materialized lazily, so every LSM path works on it
unchanged and a point read decodes one row. A new authority method `column_scan` returns a
stateful scan that reads only the requested columns: it merges the sources by sequence on the
small sections (sequence, ts, kind), gathers the requested values of the winners, and skips the
value decode of blocks whose zone maps exclude the filter.

### Decisions taken by agent judgment (delegated 2026-11-13)

1. **Column-format runs inside the LSM, instead of segments with timestamped delete bitmaps and
   generations (ADR-0015 as proposed).** The proposal is a second storage engine: persisted
   segments, per-segment delete bitmaps carrying `commit_ts`, a delta, a row locator for updates
   (an update must find the segment and position of the row's current version to mark it
   deleted), a delete-bitmap compaction beside the segment compaction, generation lists in the
   root, and its own checkpoint and recovery path. An LSM by `RowId` whose runs are columnar has
   the same properties with machinery P1 has already crash-tested: newest-wins merge by
   `(sequence, ts)` *is* a timestamped delete (a later version or tombstone ends the earlier one
   at its `ts`); old runs stay readable for readers that hold the old root and are retired
   through the 13b retire queue (the "generations"); the lower bound never rises above the
   version horizon (13b's `prune`); compaction is forced by memtable size and WAL volume (13b
   freezes, rule A); one checkpoint timestamp per table (the 13b entry); `RowId`s do not depend
   on positions (README invariant 4). **What it gives up:** (a) segment-scale scans: every scan
   merges the sequence, ts and kind sections of every source, and blocks hold at most 1 024
   entries; zone maps save decode CPU, never I/O; (b) the key → `RowId` → segment position
   point read (a point read probes runs as in 13b); (c) independent evidence: column and LSM
   tables share everything above the block, so the column-vs-LSM differential mostly exercises
   shared code (criterion 2 names the primary evidence); (d) the segment reader the Phase 14
   narrowing counted on for paging representations (moved to P2, Scope). P1 has no performance
   exit criterion for column-primary scans; criterion 5 measures the gain over row-primary
   tables and Phase 17 records what a segment-scale layout would add. **Flagged for the P1 joint
   review.** ADR-0015 is rewritten (it was `Proposed`, never accepted), keeping the proposal as
   its first alternative.
2. **One phase, not 15a and 15b.** Updates and deletes come with the LSM.
3. **Storage selection** (details under "Storage selection"): `TableStorage::Column` (catalog
   tag 3); `RowStorage::Column` makes new tables column-primary;
   `EngineConfig::column_primary_tables` names tables created column-primary under
   `RowStorage::Lsm` (mixed databases); under `RowStorage::Reference` both are `Unsupported`,
   like LSM tables (ADR-0013: a reference engine runs on references only). The Phase 8 in-memory
   test authority (`columnar_tables`) is unchanged and unrelated. `RIZZDB_STORAGE=column` makes
   `RowStorage::Column` the default of `EngineConfig::default()` in debug builds (like
   `RIZZDB_LSM_TINY`).
4. **The key tree stays row-format.**
5. **Block bounds:** a column block closes at `LsmConfig::max_block_entries` entries (default
   1 024, the 13b step bound `MAX_BLOCK_ENTRIES`; tiny 16; a writer setting only, never a
   decode rule) or when its estimated encoded size
   reaches `LsmConfig::column_block_bytes` (default 16 KiB, tiny 1 KiB), whichever comes first.
   16 KiB: the L1 table gets ≈ 740 entries per block (good for scans), the 4× table ≈ 70 (point
   reads stay cheap, criterion 4). Tiny settings give several blocks per run, so cross-block
   cursors, index search, zone skipping inside a run and chunk resume inside a run are
   exercised under `RIZZDB_LSM_TINY`.
6. **Text and Json per block:** a block dictionary or plain, chosen by a canonical rule (C7).
   Nothing per column stays resident outside a block (larger-than-memory, criterion 4).
7. **Zone maps** per block and value column, Json excluded: min and max of the non-NULL values
   (Int64, Float64 canonical, Bool; Text as byte strings truncated to 16 bytes, the max rounded
   up so it stays an upper bound, C11), and the NULL count. Stored in the zone block, pinned in
   the `RunHandle` (per block and column ≤ 40 B; ≈ 150 KiB per million L1 rows, ≈ 1.7 MiB per
   million 4× rows at ≈ 70 entries per block: counted as run metadata, 13b's `budget / 4`
   reporting).
8. **Columnar scans do not fill the block cache** (scan resistance): a scan looks a block up with
   `BlockCache::peek` (new: neither touches the LRU order nor counts a hit or a miss) and uses
   its raw bytes if present (decision 9), else reads the file without inserting; a scan keeps
   each source's current raw block across chunks, so no block is read twice by one scan.
9. **A cached column block keeps its raw bytes, decoded keys and lazily materialized rows.**
   At cache insert (`RunHandle::block(i)`) the whole block is **checked** (C2–C10, every slot,
   UTF-8 and canonical Json included, without allocating values) and per slot a rank array (the
   non-NULL rank of each put, `u16`) and, for plain Text and Json, an offset array (`u32` per
   non-NULL slot) are built; then `Block::value(i)` decodes row `i` on first access (one
   `OnceLock<Option<RunValue>>` per entry), which can no longer fail (`expect` on a checked
   block), and every caller of `value`/`entry` (iter.rs, compact.rs, flush.rs, run.rs point
   reads) stays unchanged. A materialized Text value from a dictionary block clones the
   dictionary's `Arc<str>` (built at insert, one per dictionary entry); from a plain block it
   allocates its own. **Charge**, fixed at insert: `size_of::<Block>() + raw.len() + 8n (row
   keys) + 8n (ts) + n (kinds) + Σ_slots (2p + 4 q_plain) + n × size_of::<OnceLock<Option<
   RunValue>>>() + Σ_dictionaries Σ arc_str_bytes(len) + Σ_entries value_heap_bytes(row as
   materialized)` (13b's `value_heap_bytes`, with dictionary strings counted once in the
   dictionary term and 0 in the rows), computed from the lengths without materializing; it is an
   upper bound of the block's heap at any time, so the cache never under-counts
   (`tests/block_charge.rs` extended).

### Storage selection

`TableStorage::{Reference, Lsm, Column}` with `fn is_lsm(self) -> bool` (true for `Lsm` and
`Column`); `RowStorage::{Lsm, Reference, Column}` with `is_lsm()` likewise. Every site that
branches on LSM today switches to `is_lsm()` or matches the three values:

| Site | Change |
| --- | --- |
| `rizzdb-log/src/codec.rs:432–450` (`CreateTable` encode) | `kind_version` 2 and the storage byte for `Lsm` (2) **and `Column` (3)**; under `FORMAT_1` creating a column table is `Unsupported` (as an LSM table is) |
| `codec.rs:521–526` (decode) | tag 3 → `Column`; any other unknown tag stays "invalid storage kind" |
| `rizzdb-txn/src/lib.rs:517` (WAL segment cap) | `row_storage.is_lsm()` |
| `lib.rs:900–951` (`new_authority`), `:968–1033` (`open_authority`) | `def.storage.is_lsm()` builds/opens `LsmAuthority` with the block format of `def.storage` |
| `lib.rs:911–913`, `:982` (`lsm_unsupported`) | also for `Column` under `RowStorage::Reference` |
| `lib.rs:1877–1883` (storage at creation) | a name in `columnar_tables` (the Phase 8 test authority) wins as today; else `Column` if `row_storage == Column` or the name is in `column_primary_tables` (`Unsupported` under `Reference`); else as today |
| `lib.rs:979–1006` (`open_authority`) | the component must match `def.storage` (`Lsm`/`Column` ↔ an LSM entry, `Reference` ↔ full-state); a mismatch is `CheckpointCorrupted` (today the component alone decides) |
| `rizzdb-bench/src/crash.rs:401` (`lsm = storage == Lsm`) | `storage.is_lsm()` |
| `rizzdb-txn/src/recovery.rs:326` (replay spills) | `is_lsm()` |
| `lsm_status`, `lsm_stats`, `lsm_freeze`, `lsm_flush`, test hooks | accept column tables (they are LSM tables) |

The storage-parametrized suites gain `Column`: `tests/differential.rs` (a `column_config()` and
the identical-history comparison over three storages), `tests/checkpoint.rs`
(`storage_config`), `tests/persisted_recovery.rs` (the `[Reference, Lsm]` loop),
`tests/lsm.rs` and `tests/lsm_campaign.rs` (mixed databases), `rizzdb-bench` crash loop,
latency and the 4× run (`--storage column`), `tests/process_kill.rs` (its `lsm: bool` becomes
`RowStorage`). Suites that pin `RowStorage::Lsm` for LSM-specific behavior stay as they are.

### Types and interfaces

```rust
// rizzdb-lsm/src/run.rs
/// How a run's data blocks are encoded (run header byte 17; 0 for every 13b run).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockFormat {
    /// 13b: entries (key, ts, kind, value), row images as `put_row`.
    Entries,
    /// Phase 15: column-wise, for the row tree of a table with these columns (type and
    /// nullability; the `TableDef` the rows were encoded with, ADR-0020).
    Columns(Arc<[ColumnSpec]>),
}
pub struct ColumnSpec { pub data_type: DataType, pub nullable: bool }

/// `RunOptions` loses `Copy` (it holds a `BlockFormat`) and gains `format`,
/// `max_block_entries` and `column_block_bytes`; `CompactionConfig` and `FlushJob` pass them
/// through; `LsmEnv::open_run(run, tree, table, format)` passes the format to `RunHandle::open`.
pub struct RunOptions { /* 13b fields */ pub format: BlockFormat,
    pub max_block_entries: usize, pub column_block_bytes: usize }

impl RunWriter {
    /// Unchanged signature. For a column run, decodes the `put_row` value into the open
    /// block's sections; a row that does not type-check against the format (wrong width,
    /// type, NULL in a NOT NULL column) returns `StorageCorrupted` and poisons the writer (a
    /// caller bug; never a panic). `bytes()` includes the open block's estimated encoded size
    /// (compaction's output splitting). `RunProps::data_bytes` stays the sum of the `put_row`
    /// lengths (checked against the manifest's `RunRef` at open, `run.rs:1084`).
    pub fn push(&mut self, key: &[u8], ts: Timestamp, value: Option<&[u8]>) -> Result<()>;
}

impl RunHandle {
    /// Reads and checks the footer (as 13b), then the header: the format byte must match
    /// `format` (C1) before the meta region is read; a column run's zone block is read and
    /// pinned.
    pub fn open(vfs: &dyn Vfs, run: &RunRef, tree: Tree, table: TableId, format: &BlockFormat)
        -> Result<Self>;
    /// The zone maps of block `i` (column runs; one per zoned column, decision 7).
    pub fn zones(&self, i: usize) -> Option<&[Zone]>;
    /// Block `i`'s raw bytes with the CRC and the section directory checked (C2, C3); from the
    /// cache if the block is cached, else from the file without inserting (decision 8).
    pub fn read_raw(&self, i: usize) -> Result<RawColumnBlock>;
}

/// A column block's bytes, CRC and section directory checked.
pub struct RawColumnBlock { /* bytes, directory */ }
impl RawColumnBlock {
    /// Sequences, timestamps and kinds (C4–C6).
    pub fn decode_keys(&self) -> Result<BlockKeys>;
    /// The values of column slot `c` (C7–C10 for that column, C11 against its zone).
    pub fn decode_column(&self, c: usize, keys: &BlockKeys) -> Result<rizzdb_core::Column>;
}
pub struct BlockKeys { pub sequences: Vec<u64>, pub ts: Vec<Timestamp>, pub puts: Vec<bool> }

pub struct Zone { /* min, max as scalars or byte strings, nulls, flags (C11) */ }
impl Zone {
    /// Whether some non-NULL value of the block could lie in `range` (false positives allowed,
    /// false negatives never; byte-string comparison for Text).
    pub fn may_match(&self, range: &ValueRange) -> bool;
}

// rizzdb-txn/src/authority.rs
pub trait Authority {
    // …
    /// A scan of the rows visible at `ts`, as batches of `columns` (table columns, in this
    /// order), keeping rows whose `filter` column lies in the range (NULL never matches; the
    /// filter column is read for every winner even if it is not in `columns`; `filter` is
    /// validated against the column type: `TypeMismatch`). Same snapshot and pin rules as
    /// `scan_chunk`. Default: a `ColumnScan` over `scan_chunk` that projects and filters.
    fn column_scan(&self, ts: Timestamp, columns: &[ColumnId], filter: Option<&ValueRange>)
        -> Result<Box<dyn ColumnScan + '_>>;
}

pub trait ColumnScan {
    /// The next chunk: examines at most `max` sequences (13b's chunk rule) and returns the
    /// passing winners among them, in `RowId` order; an empty batch with `more == true` is
    /// legal (callers loop). Holds no lock between calls; the LSM implementation holds the root
    /// it loaded at creation for the scan's life (its runs are retired only after the scan is
    /// dropped: a long scan delays file deletion, never correctness).
    fn next_chunk(&mut self, max: usize) -> Result<ColumnChunk>;
}
pub struct ColumnChunk { pub batch: Batch, pub more: bool }

// rizzdb-txn/src/txn.rs
impl Txn<'_> {
    /// The table's visible rows at the snapshot as a batch of `columns`, filtered, with the
    /// write-set overlay (below), through `Authority::column_scan` in chunks of `work_batch`.
    /// Under the read guard.
    pub fn scan_table_columns(&self, t: TableId, columns: &[ColumnId],
        filter: Option<&ValueRange>) -> Result<Batch>;
}

// rizzdb-core/src/query.rs
pub enum AccessPath { Row, Column, Index, /// Phase 15: the authority's columnar scan.
    TableColumns }
```

`LsmStats` gains `column_blocks_read` (raw reads from the file), `column_blocks_cached` (raw
blocks taken from the cache), `column_values_decoded`, `column_values_skipped`.

### Data formats

**Run header** (13b: `envelope (16) | tree (16) | 3 × 0 (17–19) | table (20–23)`): **byte 17
is the format** (0 `Entries`, 1 `Columns`); bytes 18–19 stay 0. A 13b run has 0, so it
decodes unchanged.

**Footer:** the 13b 64-byte footer (`NXRF`) unchanged, except that the **reserved bytes 24–28
hold `zones_len: u32`** (0 for an entries run). The zone block lies between the properties and
the footer: the layout check becomes `props_offset + props_len + zones_len == footer_at`, and
`meta_crc` covers the index, filter, properties and zone block in that order. `footer_crc`
and the manifest's `RunRef.footer_crc` are unchanged (bytes 60–64). A 13b binary rejects a
column run at "footer reserved bytes" (its footer check, `run.rs:321`, runs first); a Phase 15
database is rejected earlier, at "invalid storage kind 3" in the catalog (`codec.rs:522–526`).

**Column data block** (integers little-endian; bitmaps LSB-first, bit `i` of byte `i / 8`,
padding bits 0; `n` entries, `p` puts, `s` column slots):

| Part | Layout |
| --- | --- |
| Counts | `n: u32` \| `p: u32` \| `s: u16` \| `0: u16` |
| Directory | `(offset: u32, len: u32)` × (3 + `s`) for the sections below, offsets from the block start, ascending and contiguous |
| Sequences | FOR (below) of `n` values |
| Timestamps | FOR of `n` values |
| Kinds | bitmap of `n` bits (1 = put) |
| Value slot `c` (`c < s`) | `encoding: u8` \| validity bitmap of `p` bits (1 = non-NULL) \| data over the `q_c` non-NULL slots |
| Trailer | `crc: u32` = crc32c of everything before it |

**FOR:** `base: u64 (i64 for Int64 values) | width: u8 | ⌈count × width / 8⌉ bytes` of
`value − base`, packed LSB-first; `base` = the minimum, `width` = bits of `max − base` (0 when
all equal); zero values: `base` 0, `width` 0, no bytes. **Encodings** (byte, per slot type):
Int64 FOR (1); Float64 plain, 8 B canonical per non-NULL slot (2); Bool bitmap of `q_c` bits
(3); Text and Json dictionary (4: `k: u32 | k × (len: u32, bytes)` sorted by bytes, unique,
then the codes FOR-packed per non-NULL slot) or plain (5: `(len: u32, bytes)` per non-NULL
slot). A slot with `q_c = 0` has its encoding byte (Int64 1, Float64 2, Bool 3, Text and Json 5) and
its validity bitmap; its data is then the encoding's empty form: Int64 the empty FOR (9 bytes,
C5), the others no bytes.

**Zone block:** per data block: `s: u16` (the block's slot count) then, per **zoned** slot `c <
s` (every slot but Json, in slot order): `nulls: u32 | flags: u8` (bit 0: has values; bit 1: max
rounded up; bit 2: max unbounded; bits 1 and 2 only for Text and never both; bits 3–7 zero)
and, when bit 0 is set, `min` and, unless bit 2 is set, `max`: Int64 and Float64 8 B (Float64
canonical, ordered by `F64`'s total order, NaN after +∞), Bool 1 B (0 or 1), Text `len: u8 |
bytes` with `len = min(value length, 16)` for `min` and as C11 for `max`.

**Decode rules** (each failure is `StorageCorrupted` naming the rule; "always" = checked by
`read_raw` and by `Block` decode):

- **C1** (open) the header's format matches the table's storage (`Column` ↔ 1, `Lsm` ↔ 0); the
  key tree is always 0; `zones_len` is 0 for an entries run, non-zero for a column run.
- **C2** (always) block CRC; counts `1 ≤ n ≤ MAX_BLOCK_ENTRIES` (the format constant 1 024, as
  13b's `run.rs:1060`; entries runs keep their 13b checks), `p ≤ n`, the reserved `u16` zero;
  `s ≤` the run's slot count (properties `schema_columns`) and, in Phase 15, `s` equals the
  format's column count (Phase 16 relaxes it, below).
- **C3** (always) the directory has 3 + `s` sections, ascending, contiguous, starting after it,
  ending at the trailer (every byte belongs to one section).
- **C4** (always, with the run's index) sequences ascend, an equal sequence only with a
  strictly lower ts (13b entry order); the block's last `(sequence, ts)` equals its index
  entry's `last_key` and `last_ts`; its first entry follows the previous block's last (13b
  `run.rs:1205–1213`); block 0's first key equals the properties' `min_key`.
- **C5** FOR canonical: `base` the minimum, differences `value − base` as `u64` (Int64 values
  are encoded as `v XOR 2^63`, order-preserving, so `base` is the biased minimum and
  `i64::MIN..i64::MAX` needs width 64), `width` minimal and ≤ 64, the packed length
  exact, padding bits 0; a FOR of zero values is `base` 0, `width` 0 and no bytes (9 bytes in
  all); dictionary codes are FOR with `base` 0.
- **C6** the kind bitmap has `p` ones; its padding bits are 0.
- **C7** per slot an encoding byte valid for its type; for Text and Json, dictionary iff the
  distinct non-NULL values `d` satisfy `2 d ≤ q_c` and `q_c > 0`, else plain (the canonical
  choice); dictionaries sorted, unique, every entry used, codes `< k`.
- **C8** validity bitmaps of `p` bits, padding 0; `q_c` = its ones; a slot of a NOT NULL column
  has `q_c = p`; a Bool data bitmap has `q_c` bits, padding 0.
- **C9** Text valid UTF-8; Json valid and canonical (ADR-0010); Float64 canonical; lengths
  inside the section.
- **C10** each section is consumed exactly.
- **C11** (zone block: the layout at open, the values per checked block) one zone per block and
  zoned slot, the zone's `s` equal to the block's; `nulls = p − q_c`; bit 0 iff `q_c > 0`; flags
  as above. **Tight** (canonical): Int64, Float64 and Bool `min` and `max` are the block's
  minimum and maximum; Text `min` is the minimum's first `min(len, 16)` bytes, `max` the maximum
  if it has ≤ 16 bytes (bits 1, 2 clear), else its first 16 bytes with the last byte below 0xFF
  incremented and the bytes after it dropped (bit 1; greater than every value it bounds), or
  unbounded with no `max` stored if all 16 are 0xFF (bit 2); Text compared as bytes.
- **C12** (open) the zone block's length is `block_count × Σ (5 + min/max sizes)` as encoded;
  every byte consumed.

**Schema changes (ADR-0020, for Phase 16):** a block records its slot count `s`; a run may
hold blocks of different `s` (a writer closes the block when a row's slot count differs); a
reader returns a missing slot (`c ≥ s`) as the column's default (Phase 16 defines defaults;
in Phase 15 every block has the format's count, C2). NOT NULL (C8) applies to present slots
only.

### Algorithms

**Writing.** `RunWriter::push(key, ts, value)` decodes a column run's `put_row` value into the
open block's section buffers and closes the block at `max_block_entries` or at
`column_block_bytes` of estimated encoded size; `finish` writes the index, filter,
properties, zone block and footer. Flush (`FlushJob`) and compaction (`Compaction`) take the
format from their options; their step bounds (one block per step) stay.

**Reading rows.** `RunHandle::block(i)` returns the cached `Block`; on a miss it reads the raw
block, checks it completely (C2–C11, decision 9), builds the rank and offset arrays and caches
a column `Block` whose rows materialize infallibly on first `value(i)`. `Block::decode(bytes,
tree, format)` gains the format (13b test uses pass `Entries`). `point_read`, `MergeCursor`,
flush, compaction and every LSM read path are otherwise unchanged; a crafted bad slot is
rejected in release builds through `block(i)` (test).

**Columnar scan** (`LsmAuthority::column_scan`):

1. At creation: load one root; sources = the active and frozen memtables (`DeltaRoot`
   cursors over `(sequence, ts, values)`), each level-0 run, and per level ≥ 1 a cursor over
   that level's runs in order (crossing run boundaries). The pin keeps `ts ≥ lower` for the
   scan's life (13b chunked-read argument).
2. Each run cursor holds its current raw block (`read_raw`), its decoded keys, and the
   decoded value columns it needed (requested columns and the filter column), decoded at the
   first winner that needs them; it moves to the next block when its keys are exhausted.
3. Merge by `(sequence asc, ts desc)` across sources; for each sequence the first entry with
   `ts ≤ T` wins; a winning tombstone, or no entry `≤ T`, hides the row; every other entry of
   the sequence is skipped. This is 13b's visibility rule for one row chain.
4. With a filter, a block whose zone for the filter slot excludes the range marks its winners
   filtered **without decoding values**; it still takes part in step 3, so its versions still
   hide older ones (skipping the block would expose an older version that may match: must-fail
   test). The debug build decodes such a block and asserts that no winner matches.
5. Winners that pass the filter append the requested values to the output **as plain columns**
   (`ColumnVec::Text`, `Json`, …; the shared `Arc<str>` of a dictionary block is cloned, not
   copied). No `Dict` output in Phase 15: `ColumnVec::Dict` is Text-only and keyed by one
   dictionary (`batch.rs:27`, `:205–213`), and a scan's chunks come from many blocks;
   dictionary-encoded results are a Phase 17 candidate. `next_chunk(max)` stops after `max`
   sequences examined.
6. The memtable sources give values per column: `DeltaRoot::value(c, entry)` (today private,
   `rizzdb-column/src/view.rs:106`) becomes public, so a memtable source reads only the requested
   columns and the filter column.

The default `column_scan` (reference authority, LSM row format) wraps `scan_chunk`, projects
and filters; `scan_table_columns` thus works on every table, and the planner chooses it only
for column tables.

**Overlay** (`Txn::scan_table_columns`, the semantics of the row overlay `txn.rs:142–156`):
drop every committed row whose `RowId` the write set holds for the table; then insert the
transaction's own `Insert` and `Update` rows of the table that pass the filter, projected to
`columns`; the result in `RowId` order, plain columns (step 5).

### Planner

For a column table (`def.storage == Column`), in order, as the Phase 6/7b rules do for the
other paths (`rizzdb-query/src/plan.rs:224–230`):

1. A primary-key equality: the row path (`get_by_key`), unchanged.
2. A primary-key range: the row path (`Scan::RowRange`, a key-tree seek, `plan.rs:154–157`),
   unchanged.
3. An equality on an indexed column: the index path, unchanged.
4. A projection covering the needed columns: the projection path (`Scan::Column`), unchanged.
5. Otherwise: `Scan::TableColumns { table, columns: needed, pushdown }`, the pushdown the first
   conjunct on a non-Json column (as `plan.rs:184`); the residual filter stays. The fallback when
   a projection does not cover the snapshot (`Plan::on_rows`, `plan.rs:262`) is `TableColumns`
   on a column table.

Forced paths: `AccessPath::Column` on a column table uses a covering projection if there is
one, else `TableColumns`; `AccessPath::TableColumns` forces the table-columns scan on any table
(through the default `column_scan` on other storages; the query differential uses it). EXPLAIN
prints `table-columns scan of <table> (<columns>)` with the pushdown. Code sites: the
`rizzdb-query` `Reader` trait (`reader.rs`) gains `scan_table_columns`; `exec.rs` an arm for
`Scan::TableColumns`; `rizzdb_txn::testing`'s fault-injecting authority wrapper (`testing.rs:351`)
forwards `column_scan` and injects its read faults into it.

### Concurrency

No new lock, no new publication protocol: column runs are immutable files read through the 13b
root (`Arc` load, no lock); a columnar scan holds its root, no lock, between chunks; the cached
`Block`'s lazy rows use one `OnceLock` per entry (no lock order); the commit section does no
new work (the memtable is unchanged). The loom models are unchanged.

### Memory

Per column run: index and filter as 13b, plus the zone block (decision 7). Cached column
blocks: charged at their fully materialized size (decision 9). A columnar scan: per source one
raw block (≤ `column_block_bytes` plus one row) and its decoded sections (≤ 1 024 × (8 + 8 + 1)
B plus the requested columns), ≤ 21 sources (criterion 4), plus one output chunk.

### ADR changes on acceptance

**ADR-0015** is rewritten and accepted: its decision becomes decision 1 (column-format runs in
the LSM, the key tree, `column_scan` with zone-map decode skipping); the proposal (segments,
timestamped delete bitmaps, generations, row locator) becomes its first alternative, with why it
was not chosen; consequences: decision 1's "gives up" list. **ADR-0013:** the trait gains
`column_scan` with a default; `AccessPath::TableColumns`. **ADR-0014:** run header byte 17 is the
block format; footer bytes 24–28 the zone block length. **ADR-0020:** column blocks record their
slot count (above).

## Test plan

| Test | Kind | Proves |
| --- | --- | --- |
| Column block codec round trip (all types, NULLs, tombstones, versions, 1 and `max_block_entries` entries, 0 B and 64 KiB Text/Json, dictionary and plain, `q_c = 0` slots), canonical re-encode equality; zone maps of every type including Text longer than 16 bytes at the upper edge (must-fail: an unrounded prefix max loses a matching row) | proptest + unit | 1, 2 |
| Each of C1–C12 violated by a crafted run or block with valid CRCs; every truncation and bit flip of a small column run | unit + proptest | 1 |
| 13b runs open unchanged; a column run under an LSM table and a row run under a column table rejected at C1; a 13b `RunHandle::open` of a column run rejected at "footer reserved bytes" | unit | 1, 9 |
| Writer: a row of the wrong width or type, or NULL in a NOT NULL column, returns `StorageCorrupted` and poisons the writer | unit | 1 |
| Lazy rows: `block(i)` then `value(j)` equals the entries decode; cache charge equals the materialized size | proptest | 2, 4 |
| Authority equivalence (13b's proptest) with the column format | proptest | 2 |
| Model differential `RowStorage::Column` (tiny settings), and column vs LSM vs reference on identical histories, with reopens | proptest | 2 |
| `column_scan` / `scan_table_columns` = projection of `scan` (random ts, columns, filters on every type, chunk sizes, overlay with updates into and out of the range, deletes, inserts), on column, LSM and reference tables | proptest | 2 |
| Zone skipping: a filter outside every block decodes no value; a block whose newest version fails the filter still hides an older matching version (must-fail: skipping the block); chunk resume inside a block and across runs of a level | unit | 2, 5 |
| Query differential with column tables (row, `TableColumns`, projection paths; EXPLAIN) | proptest | 2, 5 |
| Storage selection: `CreateTable` round-trips tag 3; `FORMAT_1` and `RowStorage::Reference` refuse column tables; `column_primary_tables` under `Lsm` | unit | 9 |
| Crash at every operation: column flush, merge compaction, checkpoint, recovery with replay and spill | crash | 3 |
| Crash loop `--storage column` 20/20 × seeds 1–10; process kill with a column table 20/20 | crash | 3 |
| 4× run `--storage column` with the fourth reader and the columnar verification | measurement | 4 |
| `column-scan` measurement, bytes on disk | measurement | 5 |
| Latency run and work bound with column tables | measurement + CI | 6 |
| Write amplification 600 s `--storage column`, run bytes per tree | measurement | 7 |
| Projection and index on a column table: persist, reopen, `builds` 0 | integration | 8 |
| Mixed databases (reference, LSM, column) in the differential and the recovery matrix; `RIZZDB_STORAGE=column` CI job; full DoD | regression | 9 |

## Open questions

None. Decided by agent judgment (delegated 2026-11-13): decisions 1–9.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer
`Work-Item: phase-15/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1a | `rizzdb-lsm`: column block codec (`BlockFormat`, `ColumnSpec`, byte packer, encode, `RawColumnBlock`, `decode_keys`, `decode_column`, the full check with rank and offset arrays, zones and `Zone::may_match`), the block-local rules (C2 but `schema_columns`, C3, C4 without the index, C5–C11) | Codec proptests, zone tests (rounding must-fail), one crafted block per rule and per canonical clause | — | Reviewed | `c42d593`; review: commit "items 1a–1b review fixes" |
| 1b | `rizzdb-lsm`: run format (header byte 17, footer `zones_len`, zone block, C1, C12), `RunWriter` and `RunHandle` with the format, lazy-row column `Block` in the cache, `RunOptions`/`CompactionConfig`/`FlushJob` plumbing, `max_block_entries`, `column_block_bytes` | Exit 1 run tests; 13b run tests unchanged; lazy-row proptest | 1a | Reviewed | `25943ea`; review: commit "items 1a–1b review fixes" |
| 2a | `TableStorage::Column` (tag 3, codec, `is_lsm`), `RowStorage::Column`, `column_primary_tables`, `RIZZDB_STORAGE`, every site under "Storage selection"; the LSM authority with the column format (create, open, flush, compaction, spills); model differential and authority equivalence with column tables | Exit 2 (row interface), 9 (selection); `RIZZDB_STORAGE=column cargo nextest run --workspace` passes | 1b | Reviewed | `70bb3bf`; review: commit "item 2a review fixes" |
| 2b | Parametrized suites with column tables, mixed databases (differential, recovery matrix), crash at every operation of a column flush, compaction, checkpoint and recovery with spill | Exit 3 (crash at every operation), 9 (mixed) | 2a | Reviewed | commit "Phase 15 item 2b"; review fixes |
| 3a | `Authority::column_scan`, `ColumnScan` (default; LSM columnar merge with zone skipping, the debug check, `BlockCache::peek`, `DeltaRoot::value` public; stats), the fault wrapper; the columnar-scan proptest without overlay | Exit 2 (columnar), 5 (zone skipping) | 2a | Reviewed | `ebb02e5`; review: commit "items 3a–3b review fixes" |
| 3b | `Txn::scan_table_columns` with the overlay, `AccessPath::TableColumns`, planner rules, EXPLAIN, `Reader` and `exec.rs`, query differential | Exit 2 (overlay, query differential), 5 (functional) | 3a | Reviewed | `9c5b9fe`; review: commit "items 3a–3b review fixes" |
| 4 | Harnesses: crash loop, latency and write amplification `--storage column`, process kill over `RowStorage`, 4× run `--storage column` with the fourth reader and the columnar verification, `column-scan` experiment; CI job `storage-column`; first measurement of every measured criterion with the estimate comparison | One run of each with figures and the comparison recorded | 2b, 3b | Reviewed | `75caa64`; review: commit "item 4 review fixes" |
| 5 | Campaign and close: crash loop 20/20 × seeds 1–10, process kill, representations on column tables, final measurements × 3, `docs/archive/experiments/phase-15-results.md`, spec results and retro, P1 plan (the representation-paging move to P2) and README | Exit 3–9 | 4 | Implemented | commit "Phase 15 item 5" |

**Parallelism.** 1a is independent of the engine; 1b needs 1a; 2a needs 1b; 2b and 3a need 2a
and may run in parallel; 3b needs 3a. C4's index checks and C2's `schema_columns` need run
context: tested in 1b. FOR packing: `rizzdb-column`'s `Packed` is crate-private and word-based
(`segment.rs:23–40`); 1a adds a byte-granular packer in `rizzdb-lsm` (`colblock::pack`), with its
own proptests. Reviews of
item N may run while N+1 is implemented (13a retro), with fixes as separate commits.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

**Item 1a** (column block codec, `rizzdb-lsm/src/colblock.rs`). Each point below is decided by
agent judgment (delegated 2026-11-13).

- **Int64 FOR** encodes `v XOR 2^63` (order-preserving), so the unsigned FOR rule (base the
  minimum, minimal width) applies unchanged; C5 states it.
- **API:** `ColumnBlockBuilder` (push with the fit check, `finish` returning the block and its
  zones), `RawColumnBlock::parse` (C2 block-local, C3), `decode_keys` (C4 order, C5, C6),
  `check_slot` (C7–C10, C11 against a given zone; returns the `SlotIndex` of non-NULL ranks,
  plain offsets and the decoded dictionary), `value(c, index, j)` (random access, infallible
  after the check), `decode_column`, `CheckedBlock::check` and `row(i)`, `Zone::of`,
  `Zone::may_match`, `encode_zones`/`decode_zones`. `CheckedBlock` is what item 1b's cached
  block keeps.
- **Canonical checks** are the encoder's choices re-derived: the zone of a checked slot must
  equal `Zone::of` of its values; plain is rejected where the dictionary is canonical and the
  reverse; dictionaries sorted, unique and fully used.
- **Tests** (`colblock/tests.rs`): the round-trip proptest (1–5 columns of every type, NULLs,
  tombstones, versions, up to `MAX_ENTRIES` entries, Text up to 64 KiB) also re-encodes the
  decoded entries to the same bytes and round-trips the zone block; every single-bit flip
  rejected; zones have no false negatives (all zoned types, every bound kind); the rounded Text
  maximum (must-fail: an unrounded prefix excludes a matching row); NULL-only slots and
  tombstone-only blocks; the builder's fit errors; one crafted block per rule C2–C11 (C2 counts,
  reserved bytes, `p > n`, slot count; C3 a section gap; C4 order; C5 base and width; C6 kinds;
  C7 encoding and the canonical choice; C8 NOT NULL; C9 UTF-8; C10 an unconsumed byte; C11 a
  zone off its values); packing at every width 0–64.

**Item 1b** (column run format). Each point below is decided by agent judgment (delegated
2026-11-13).

- **`RunHandle::open` keeps its signature** and opens an entries run; `open_format(…, format)`
  is the new entry point (the LSM authority passes the table's format in item 2a). C1 thus
  rejects a column run opened through `open`. `RunWriter::new` forces `Entries` for the key tree
  whatever the options say (decision 4), so a flush passes one `RunOptions` for both trees.
- **Footer bytes 24–28** are `zones_len`; the 13b "footer reserved bytes" check moved to `open`
  as C1 (`zones_len` 0 exactly for an entries run). The layout check includes the zone block.
- **`Compaction::with_format`** sets the row tree's output format (the `CompactionConfig` stays
  `Copy`); `RunOptions` is `Clone`, no longer `Copy`.
- **Cached column block:** `Block::decode_columns` keeps a `CheckedBlock` and one `OnceLock`
  per entry; `Block::column_block()` exposes it (the columnar scan's raw bytes). The charge adds
  the struct, raw bytes, keys, per-entry arrays (key ends, Block ts, `BlockKeys` sequences and
  ts, kinds, put index, `OnceLock`), the `SlotIndex` structs and their arrays, the directory,
  and the materialized rows (dictionary strings once): measured 75 599 against 75 515 bytes
  live after materializing every row (`block_charge.rs`, an upper bound within 0.2 %).
- **`read_raw`** takes a cached block's raw bytes through `BlockCache::peek` (no LRU touch, no
  hit or miss counted), else reads the file without inserting; `check_keys` applies C4's index
  rules to a raw block's keys.
- **Tests** (`tests/column_runs.rs`): round trip at block bounds from 2 entries to the
  defaults, with and without a cache (cursors, point reads at several timestamps, raw blocks
  with their keys checked, zones equal to the values'); lazy rows equal the entries and the
  charge covers raw bytes and rows; every truncation and every bit flip rejected; C1 both ways
  and the key tree's forced entries format; a row that does not fit poisons the writer;
  `read_raw` peeks the cache without counting or inserting. The 13b run tests pass unchanged.

**Item 2a** (column-primary tables in the engine). Each point below is decided by agent judgment
(delegated 2026-11-13).

- **Selection:** `TableStorage::Column` (`is_lsm()`), catalog tag 3 (`codec.rs`, its test now
  round-trips 3 and rejects 4); `RowStorage::Column` (`is_lsm()`), `RIZZDB_STORAGE=column` makes
  it the default in debug builds (`RowStorage::default`, which `EngineConfig::default` uses);
  `EngineConfig::column_primary_tables`; creation precedence as specified (`columnar_tables`
  first; `Unsupported` under `Reference`). The LSM sites (`new_authority`, the WAL segment cap,
  replay spills, the bench's crash loop and latency harness) use `is_lsm()`.
- **No `FORMAT_1` refusal:** `encode_record_as(…, FORMAT_1)` is crate-private and used only by
  tests (the engine always writes format 2), so the spec's "creating a column table under
  `FORMAT_1` is `Unsupported`" protects nothing; not implemented (decision log row 17).
- **`open_authority`** rejects a component of the other storage family
  (`CheckpointCorrupted`), after the `Unsupported` check of a reference engine (whose message
  stays the more useful one); test `open_authority_rejects_a_component_of_another_storage`.
- **The LSM authority** holds the row tree's `BlockFormat` (`block_format(def)`): runs open with
  it (`LsmEnv::open_run`), flushes write with it (`tuning_options`), row-tree compactions with
  `Compaction::with_format`; `LsmConfig` gains `max_block_entries` (1 024, tiny 16) and
  `column_block_bytes` (16 KiB, tiny 1 KiB).
- **Tests:** `column_engine_matches_model_on_3k_histories` (model differential, tiny
  settings); `lsm_engine_matches_the_reference_engine*` now compares the reference, LSM and
  column engines on identical histories with random storage steps (the 13b version built its
  "reference" engine from the LSM config: fixed, decision log row 18);
  `column_authority_equals_the_reference` (13b's authority-equivalence proptest on column
  runs; the unit tests' tiny config now has 4-entry column blocks); `tests/column_tables.rs`
  (column runs on disk with format byte 1 beside the key tree's 0, the storage survives a reopen
  under `Lsm`, a reference engine refuses it; a database mixing column, LSM and Phase 8 test
  tables round-trips; `column_primary_tables` under `Reference` is `Unsupported`). The workspace
  suite with `RIZZDB_STORAGE=column`: 803 of 804 passed, the one failure was the ordering of the
  new mismatch check (fixed above).

**Item 3a** (`Authority::column_scan`). Each point below is decided by agent judgment (delegated
2026-11-13).

- **Signature:** `column_scan(ts, def, columns, filter) -> Box<dyn ColumnScan>`; the table's
  `TableDef` is an argument (the trait has no definition accessor, and the default needs the
  column types for empty batches); `column_scan_args` checks column ids (`UnknownColumnName`)
  and the filter's type (`TypeMismatch`). The scan starts at the table's first row (no `after`):
  `scan_table_columns` reads a whole table, chunk by chunk.
- **LSM merge** (`lsm/colscan.rs`): sources are the active and frozen memtables, each level-0
  run and one cursor per level ≥ 1 over its runs; each sequence's newest entry at or below the
  snapshot wins (13b's visibility rule), candidates' values are read while their block is
  current (a later source may supersede them); a run block's value slots are decoded once, at
  its first candidate; a zone-excluded block's candidates are `Filtered` (never decoded) but
  still win against older versions (must-fail checked: dropping them from the merge fails
  `a_zone_excluded_block_still_hides_older_versions`); the debug build decodes an excluded
  block's filter column and asserts no value matches. Entries runs (LSM tables) are read through
  the cached row-form block, so the same merge serves both formats. `DeltaRoot::value_of(c,
  entry)` is public (memtables read one column at a time).
- **Stats:** `LsmStats::column_blocks_read`, `column_values_decoded`, `column_values_skipped`
  (the spec's `column_blocks_cached` is not kept: a `read_raw` that found the block cached is
  not told apart; Phase 17 can add it if a measurement needs it).
- **Fault wrapper:** `testing`'s faulty authority forwards `column_scan` and checks its read
  fault before the scan and before every chunk.
- **Tests:** the authority-equivalence proptests (LSM and column) compare `column_scan` with the
  reference's `scan` projected and filtered after every step, at three snapshots, for three
  column sets, four filters (one excluding every zone) and chunk sizes 1, 3 and 1 000; the
  zone-exclusion test above.

**Item 3b** (`scan_table_columns`, planner). Each point below is decided by agent judgment
(delegated 2026-11-13).

- **`Txn::scan_table_columns`** reads the authority's scan in chunks of `work_batch`, drops the
  committed rows the write set holds for the table and merges the own `Insert`/`Update` rows
  that pass the filter in `RowId` order; output columns are plain (`push_from` keeps a chunk's
  values without re-decoding).
- **Planner** as specified: key equality → point lookup, key range → `RowRange` (column tables
  only; LSM and reference tables keep the Phase 6 order), index equality, covering projection,
  else `TableColumns` with the first non-Json conjunct pushed down. A forced `Column` on a
  column table without a covering projection plans `TableColumns`; `AccessPath::TableColumns`
  is forceable on every table (the default `column_scan`). `Plan::on_rows` (the automatic
  fallback) plans `TableColumns` on a column table unless the key answers. EXPLAIN prints
  `TableColumnsScan <table>` with the pushdown. `pushdown_of` is shared with the projection
  path. `Reader::scan_table_columns` and `exec.rs`'s `Scan::TableColumns` arm added.
- **Tests:** the query differential runs every query also through the forced `TableColumns`
  path (equal to the row path on reference, LSM and column tables, own writes included: 9 457
  queries in the column suite alone) and a new suite on column tables
  (`queries_match_the_reference_on_column_tables`, 1 500 seeds; the automatic planner chose
  `TableColumns` 189 times there, so its assertion is > 100: projections and indexes win the
  rest); `column_table_planner_rules_and_explain` (each rule, the forced paths, EXPLAIN, an LSM
  table through the forced `TableColumns`); `scan_table_columns_overlays_own_writes_on_every_storage`
  (updates into and out of the filter range, a delete, inserts, on three storages).

**Item 2b** (parametrized suites, mixed databases, crash at every operation). Each point below
is decided by agent judgment (delegated 2026-11-13).

- **Crash at every operation with column tables** (column blocks of at most 16 entries or 256
  bytes, so runs have several blocks): `a_column_merge_compaction_crashed_at_every_operation`
  and `a_column_checkpoint_with_frozen_memtables_crashed_at_every_operation`
  (`lsm_campaign.rs`), `a_column_spilling_recovery_crashed_at_every_operation`
  (`lsm_storage.rs`: a recovery that replays and spills into column runs and installs them at
  its re-persist), `crash_at_every_operation_of_a_checkpoint_wal_interleaving_with_column_tables`
  (`checkpoint.rs`; its storage checks use `is_lsm()`). A column flush is crashed at every
  operation inside the checkpoint cases (the checkpoint flushes the frozen memtables).
- **Mixed databases:** `mixed_databases_match_the_model_and_the_reference_engine` runs each
  history three ways beside the legacy reference table (`items` LSM, column-primary,
  reference), all equal to the model and to each other; `column_tables.rs`'s mixed test covers a
  column, an LSM and a Phase 8 test table in one engine across a reopen.
- **Representations on column tables** (criterion 8, small scale):
  `loaded_representations_are_attached_when_open_returns` loops over the three storages.
- The crash loop with column tables (item 2a's review) and the process-kill parametrization are
  item 4's harness work.

**Item 4** (harnesses and first measurements). New counters: `LsmStats::row_tree_bytes` (run
bytes of row-tree outputs), `LsmStats::column_bytes_read` (block bytes the column scan read),
`LsmStatus::row_run_bytes`; the latency report gains `LsmLine::row_tree_bytes` and the debt
step's split (`debt_run_bytes`). `rizzdb-memory larger-than-memory --storage column` runs the
fourth reader and the columnar verification; `rizzdb-experiment column-scan` runs both sides on
`SimVfs` (decision log row 20). `process_kill` and `work_bound` gained column-table tests; CI
job `storage-column`. The suite with `RIZZDB_STORAGE=column` found two planner tests of
row-table rules (`rizzdb-query/tests/query.rs`) that a column-primary default changes; they now
pin a row table (`row_engine`).

First measurement (one run each, release binaries of `f364a5a`, 2026-11-14 00:50–01:20 UTC, no
other load):

| Criterion | Measured | Estimate | Verdict |
| --- | --- | --- | --- |
| 5: `SUM(value)`, `COUNT(*)` by category, `SUM WHERE id < 100 000` (1 M rows, warm) | column 128 / 312 / 56 ms, row 989 / 1 375 / 97 ms: **ratios 0.13 / 0.23** / 0.58 (target ≤ 0.5 for the first two); the filtered query decoded 200 226 values and skipped 1 799 774 by zones | ratio 0.1–0.2, row path 1–2 s | **Met**; the grouped count is above the estimate's range (dictionary-coded Text decoded per value into the group map) |
| 5: bytes on disk | row tree 24.0 MB column / 71.9 MB row: **0.33**; both trees 58.6 / 106.5 MB: 0.55 | ≈ 0.3 | As estimated |
| 6: latency 60 s | p99.9 holds: Store 32, Authority 64, Projection 1, Index 1, Registry 32, Subscription 8, Lsm 2 µs; single-row `commit()` p99 **210 µs** | unchanged (190–239 µs) | **Met** |
| 7: write amplification 600 s, K = 1 | WAL / logical 2.34, with debt 10.86: **4.64×** WAL-only; run bytes per WAL byte 3.22; the row tree wrote 92.8 of 182.1 MB (51 %), the debt step 28.0 MB (all row tree) | 3.9× ± 1 (run bytes 2.27 per WAL byte, row tree ≈ 80 %) | **Met** (target ≤ 10×), within the estimate's band; the key tree's share (49 %) was underestimated (its entries are small, but every flush and L0 merge rewrites it as often as the row tree) and offsets part of the column savings; the estimate also left out Phase 14's representation files (≈ 0.4 units) |
| 4: 4× run, seed 1 | 1 186 000 rows, 268.7 MB live; heap max load / workload / reopen / verification **22.1 / 55.3 / 28.3 / 42.8 MiB** (ceiling 128 MiB), 0 of 391 samples above; fourth reader 235 scans, p50 / p99 / max 276 / 392 / 457 ms, 272 MB read per scan; columnar verification 1 213 600 rows in 5.2 s; readers 1.59 M reads in 300 s (13b LSM run: 2.84–2.88 M, **0.55×**); every read matched the digest | heap ≈ 100 MiB (margin ≥ 28); scan 1–3 s; reads 0.5–1× | **Met**; heap and scan time well below the estimate (the scan reads 16 KiB blocks once each through `peek`, without filling the cache, and decodes two columns) |

**Item 5** (campaign and close; [results](../experiments/phase-15-results.md)). Release
and `release-checked` binaries of `ce3d347` from a separate worktree. Crash loop
`--storage column` 200/200 (seeds 1–10), process kill 20/20 in release (and in every
definition of done in debug). Every measured criterion met three times: criterion 4 heap
54.2–56.3 MiB against 128 MiB, fourth-reader scans 254–266 ms p50, reads 0.58–0.61× the 13b
LSM run; criterion 5 ratios 0.12–0.13 and 0.23–0.26 (bytes 0.333); criterion 6 holds ≤ 64 µs,
`commit()` p99 177–225 µs; criterion 7 4.60–4.71×. Criterion 8 (representations on column
tables) is covered by `persisted_recovery` (its seeds cycle the three storages: projections and
indexes persist and load with no build) and by the crash campaign (17–20 loading recoveries per
seed); criterion 9 by the definition of done with `RIZZDB_LSM_TINY=1`, the `RIZZDB_STORAGE=column`
suite (817/817 at `ce3d347`) and its CI job. The scheduled column-scan, latency and first
write-amplification runs overlapped builds of Phase 16 work; they were rerun with no build
running (the results file says which).

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review 1 | 15-1 (critical) the format byte at header byte 9 lies inside the envelope's `file_id` (`files.rs:118–129`, `run.rs:454–457`) | Byte 17 (the first padding byte), bytes 18–19 stay 0 |
| spec | agent review 1 | 15-2 (critical) a truncated Text max in a zone is below the real max: false negatives (`batch.rs:443–456`) | Zones compare Text as bytes; a truncated max is rounded up (or unbounded); C11; must-fail test |
| spec | agent review 1 | 15-3 (high) `merge_batch` (`index.rs:1769`) only adds own rows; updated rows would appear twice, deleted ones stay, own rows unfiltered | Overlay specified with the row overlay's semantics (`txn.rs:142`); proptest cases |
| spec | agent review 1 | 15-4 (high) no section offsets for lazy partial decode; the cache holds decoded blocks, not bytes; C10 untestable for partial decodes | Section directory; `read_raw` / `decode_keys` / `decode_column`; rules per decode path; cached column `Block` keeps the raw bytes (decision 9) |
| spec | agent review 1 | 15-5 (high) `open` reads the footer first, so a format mismatch would fail on the footer, not C1; 80-byte footer unspecified | 64-byte footer kept, reserved bytes 24–28 = `zones_len`, zones after the properties, layout check extended; C1 after the footer as the header is read; tests expect C1 |
| spec | agent review 1 | 15-6 (high) LSM branches not listed (`codec.rs:432–450` would write a column table as version 1 → replayed as Reference; `lib.rs:517`, `recovery.rs:326`, `lsm_unsupported`) | "Storage selection" lists every site, `is_lsm()`; column tables `Unsupported` under `Reference` and `FORMAT_1`; codec test |
| spec | agent review 1 | 15-7 (high) decision 1's costs understated (projection paging, weak differential, scan cost, point reads; amending replaces the whole ADR) | "What it gives up" (a)–(d); paging moved to P2 in Scope and `p1-plan.md`; criterion 2 names the primary evidence; ADR-0015 rewritten (it was `Proposed`) |
| spec | agent review 1 | 15-8 (medium) canonical encoding under-specified | FOR base and empty case, bitmap bit order and padding, sections for `q_c = 0`, the dictionary rule, zone layouts: C5–C8, C11 |
| spec | agent review 1 | 15-9 (medium) NOT NULL not checkable from types; C8's key part not a rule; zones of skipped blocks unchecked | `ColumnSpec { data_type, nullable }`; key part removed; debug check of skipped blocks |
| spec | agent review 1 | 15-10 (medium) tiny settings give one or two blocks per column run | `max_block_entries` (tiny 16) and `column_block_bytes` (tiny 1 KiB) in `LsmConfig` |
| spec | agent review 1 | 15-11 (medium) point reads decode up to 1 024 rows per miss | Lazy rows (decision 9); 16 KiB blocks; point-read estimate and reader throughput in criterion 4 |
| spec | agent review 1 | 15-12 (medium) chunk resume re-reads blocks uncached | Stateful `ColumnScan` holding each source's raw block across chunks |
| spec | agent review 1 | 15-13 (medium) the 4× columnar range scans have no key range | Stated as filters (full merges); the fourth reader is rate-limited to one scan per second |
| spec | agent review 1 | 15-14 (medium) write-amplification estimate mixed baselines | Recomputed from the K = 1 row with the level shape and the key tree; ± 1× uncertainty stated |
| spec | agent review 1 | 15-15 (medium) "≤ 10 sources" wrong | 21 sources, raw blocks counted (≈ 1 MiB per scan) |
| spec | agent review 1 | 15-16 (medium) Phase 16 compatibility of column blocks | Per-block slot count; missing slots read the default; writer errors on mismatched rows |
| spec | agent review 1 | 15-17 (medium) planner rules missing | "Planner" section; `AccessPath::TableColumns`; EXPLAIN |
| spec | agent review 1 | 15-18 (medium) `RIZZDB_STORAGE=column` covers less than implied | Parametrized suites named; LSM hooks accept column tables; "passes in what it asserts" defined |
| spec | agent review 1 | 15-19 (medium) `scan_columns` doc vs algorithm; filter column; empty chunks; per-level cursor; filter type check | `ColumnScan::next_chunk` contract states each |
| spec | agent review 1 | 15-20 (low) criterion 5's "compacted to level 1" impossible for the row table | "No memtable and no level-0 run", source counts recorded; row entry ≈ 75 B |
| spec | agent review 1 | 15-21 (low) a 13b binary's rejection names the wrong check | "footer reserved bytes" for a run, "invalid storage kind 3" for a database |
| spec | agent review 1 | 15-22 (low) zone size per row underestimated; Json zones useless | Restated per block; Json not zoned |
| spec | agent review 1 | 15-23 (low) plumbing (`RunOptions: Copy`, `CompactionConfig`, `open_run`, `bytes()`, `data_bytes`) | Stated under "Types and interfaces" |
| spec | agent review 1 | 15-24 (low) process contradictions (measuring item; item 1 size; `column_tables` vs `columnar_tables`) | Item 4 measures; item 1 split into 1a and 1b; `column_primary_tables` |
| spec | agent review 2 | 15-25 (high) a lazily decoded row cannot report corruption (`Block::value`, `RunCursor::entry` infallible, `run.rs:876, 1317`); random access needs ranks and offsets | Whole-block check at cache insert, rank and offset arrays, infallible materialization (decision 9); release test through `block(i)`; check cost in criterion 4 |
| spec | agent review 2 | 15-26 (high) the cache charge of a column block undefined; criterion 4's cache estimate wrong | Charge formula (decision 9), dictionary strings counted once; criterion 4 restated (≈ 0.6× the rows fit) |
| spec | agent review 2 | 15-27 (medium) C2 depended on the runtime `max_block_entries` | C2 checks `MAX_BLOCK_ENTRIES`; `max_block_entries` writer-only |
| spec | agent review 2 | 15-28 (medium) C4 dropped 13b's cross-block checks (`run.rs:1205–1213`) | Added to C4; tested in 1b |
| spec | agent review 2 | 15-29 (medium) planner rule replaced `RowRange` for key ranges | Rule 2 keeps `Scan::RowRange`; `Plan::on_rows` fallback stated |
| spec | agent review 2 | 15-30 (medium) the fourth reader is a full merge, unestimated; held root's memtables and metadata | Next scan one second after the previous ends; duration and bytes recorded; held memtables and metadata in the heap estimate (margin ≥ 28 MiB) |
| spec | agent review 2 | 15-31 (medium) criterion 7 arithmetic mixed units | Recomputed: ≈ 3.9× ± 1× |
| spec | agent review 2 | 15-32 (medium) zone encoding not canonical (unbounded max, flag bits, min length, tightness, Float order, per-block slot count) | Zone layout and C11 restated (tight, `s` per block, flags, `F64` order) |
| spec | agent review 2 | 15-33 (medium) block canonical gaps (empty FOR vs empty slot, reserved `u16`, Bool padding, wrapping Int64 FOR, dictionary code base) | C2, C5, C8 and the `q_c = 0` rule restated |
| spec | agent review 2 | 15-34 (medium) dictionary output underspecified (Json, concatenated chunks, overlay `extra`) | Plain output columns in Phase 15; dictionary results a Phase 17 candidate |
| spec | agent review 2 | 15-35 (medium) reading from the cache promotes blocks and counts hits | `BlockCache::peek` |
| spec | agent review 2 | 15-36 (low) `rizzdb-column`'s `Packed` not reusable | A byte-granular packer in 1a |
| spec | agent review 2 | 15-37 (low) memtable sources decode every column (`view.rs:303`) | `DeltaRoot::value(c, entry)` made public |
| spec | agent review 2 | 15-38 (low) missing sites (`Reader`, `exec.rs`, fault wrapper `testing.rs:351`, `Block::decode`, `crash.rs:401`) | Listed (Planner, Reading rows, Storage selection) |
| spec | agent review 2 | 15-39 (low) selection precedence and component/storage mismatch | `columnar_tables` wins; `open_authority` checks the component against `def.storage` |
| spec | agent review 2 | 15-40 (low) overlay wording | "every `RowId` the write set holds for the table" |
| spec | agent review 2 | 15-41 (low) ADR-0015 "Accepted" before the spec is approved; decision log wording | ADR status "Proposed (rewritten)" until approval; log row 10 reworded |
| spec | agent review 2 | 15-42 (low) items 2 and 3 too large; the full-suite column run too late; warm or cold measurement | Items 2a/2b and 3a/3b; `RIZZDB_STORAGE=column` nextest in 2a; criterion 5 warm |
| 1a, 1b | agent code review | H1 (high) `read_raw` did not check the block's slot count against the format, so `decode_column` could index past the directory (`run.rs` `read_raw`) | Fixed (commit "items 1a–1b review fixes"): C2 slot check in `read_raw` |
| 1a, 1b | agent code review | M1 (medium) C2's run context (`schema_columns`) never checked | Fixed: `open_format` rejects a column run whose `schema_columns` differs from the format's column count (C2); test |
| 1a, 1b | agent code review | M2 (medium) `parse_for` accepted a wrapping `base + delta` (non-canonical) | Fixed: overflow rejected as C5; crafted test |
| 1a, 1b | agent code review | M3 (medium) `metadata_bytes` under-counted pinned zones | Fixed: the boxed zone slices, one `Zone` per zoned column and their Text bounds |
| 1a, 1b | agent code review | M4 (medium) the whole-block check allocated every value (decision 9 says without allocating); the charge re-decoded plain Text | Fixed: values built only for a zone check or a column decode; plain Text validated in place (`text_check`); the charge reads lengths (`text_len`) |
| 1a, 1b | agent code review | L1 (low) `decode_column` decoded each value twice | Fixed: `check_slot_values` returns the values the column is built from |
| 1a, 1b | agent code review | L2 (low) flush and compaction encoded rows to `put_row` for the column writer to decode again | Fixed: `RunWriter::push_value` takes the decoded value (a column run uses the row directly); flush and compaction call it; test: the same bytes as `push` |
| 1a, 1b | agent code review | L3 (low) `push_column` cloned the file name per entry | Fixed: errors built only on the error path (`poison`) |
| 1a, 1b | agent code review | L4 (low) C4's index checks duplicated between `read_block` and `check_keys` | Fixed: one `check_bounds` |
| 1a, 1b | agent code review | L5 (low) the block size estimate left out the directory, FOR headers and per-slot headers, and the writer's per-entry measure differed from the builder's | Fixed: `empty_estimate` counts them; `entry_estimate` is the one measure used by both |
| 2a | agent code review | H1 (high) `testing::manifest_contents` opened runs with `RunHandle::open` (entries), so every install check of a column table failed at C1 (`testing.rs` `lsm_rows`) | Fixed (commit "item 2a review fixes"): `open_format` with the table's `block_format`; test `crash_loop_recovers_every_time_with_column_tables` (3 000 rows, 4 iterations) |
| 2a | agent code review | M1 (medium) `recovery --storage column` measured LSM tables (`recovery_loaded_vs_rebuilt` hard-coded `Lsm`) | Fixed: the storage is passed through (`Lsm` or `Column`) |
| 2a | agent code review | M2 (medium) a full-state entry of an LSM/column table under a reference engine gave `CheckpointCorrupted`, not `Unsupported` | Fixed: `Unsupported` first, as for an LSM entry |
| 2a | agent code review | M3 (medium) `create_table` returned `Unsupported` before the schema and duplicate-name checks | Fixed: the reference-engine refusal after `validate` and `TableExists` |
| 2a | agent code review | L1 (low) `lsm_unsupported`'s doc attached to `component_mismatch` | Fixed |
| 2a | agent code review | L2 (low) the new unit test sat under the old test's doc comment | Fixed: each test has its own doc |
| 2a | agent code review | L3 (low) the column differential test sat under the reference test's doc comment | Fixed |
| 2a | agent code review | L4 (low) flush and compaction derived the column block settings twice | Fixed: `compaction()` takes them from `tuning_options` (the format is an `Arc`, cloned cheaply) |
| 2a | agent code review | L5 (low) `LsmAuthority::open`'s doc named `RunHandle::open` | Fixed: `open_format` with the table's format |
| 3a, 3b | agent code review | H1 (high) `colscan.rs` used `std::sync::Arc` for the root where `load()` returns `crate::sync::Arc`: the loom build did not compile | Fixed (commit "items 3a–3b review fixes"; the commits were not pushed): `crate::sync::Arc`; loom build checked |
| 3a, 3b | agent code review | M1 (medium) a `NotCovered` fallback's trace said `Row` though a column table falls back to `TableColumns` | Fixed: the trace names the fallback plan's path |
| 3a, 3b | agent code review | M2 (medium) `LsmColumnScan::next_chunk(0)` returned empty chunks with `more` forever | Fixed: `check_chunk_max` in both implementations; asserted in the equivalence proptests |
| 3a, 3b | agent code review | M3 (medium) entries runs added nothing to the column scan counters | Fixed: blocks and values counted for entries runs too |
| 3a, 3b | agent code review | M4 (medium) decoded slots skipped C11 (zone against values) in release builds | Fixed: each decoded slot is checked against its zone; a zone-excluded block is trusted (its values are not read: decoding them would defeat the skip); the debug build still checks it, and `block(i)` checks every block completely |
| 3a, 3b | agent code review | L1 (low) the overlay re-implemented `merge_batch` (`index.rs`) | Not changed: L2's single pass merges own rows while the chunks are copied, which `merge_batch` (a whole committed batch) cannot; decided by agent judgment (delegated 2026-11-13) |
| 3a, 3b | agent code review | L2 (low) committed values copied twice with own writes | Fixed: one pass over the chunks, own rows merged in |
| 2b | agent code review | 1 (medium) the mixed differential summed storage steps over both LSM storages, so one storage doing no work passed | Fixed (commit "item 2b review fixes"): a minimum per storage |
| 2b | agent code review | 2 (medium) the mixed differential did not check that `items` was stored as configured | Fixed: the table's `storage` asserted for each leg |
| 2b | agent code review | 3 (medium) the column frozen-memtable checkpoint wrote one block per flush (10 rows, 16-entry blocks) | Fixed: small column blocks and 40 rows per memtable |
| 2b | agent code review | 4 (medium) the checkpoint suites' column config used default block sizes, so their runs held one block | Fixed: `storage_config` applies `common::small_column_blocks` |
| 2b | agent code review | 5 (medium) the spilling recovery test did not assert that recovery spilled | Fixed: both tables hold row runs after the open and no spill was skipped |
| 2b | agent code review | 6 (low) `representations_load_across_reopens` and the full-state recovery matrix left column tables out | Fixed for the first (seeds cycle three storages); the matrix not changed: it tests full-state component mixes, and column recovery is covered by the spill, interleaving and differential reopen tests |
| 2b | agent code review | 7 (low) the column spill test repeated the small block settings | Fixed: `common::small_column_blocks` |
| 2b | agent code review | 8 (low) the mixed differential's doc named two engines | Fixed |
| 2b | agent code review | 9 (low) pairwise comparison of the results repeated the per-operation model check | Fixed: removed |
| 2b | agent code review | 10 (low) the column config was rebuilt in every seed | Fixed: built once |
| 4 | agent code review | 1 (medium) the columnar verification's 65 536-key scans each merge the whole table (quadratic in the table) | Not changed: the spec asks for those filters (criterion 4); at ≈ 1.2 M keys it is ≈ 19 merges |
| 4 | agent code review | 2 (medium) the small-scale test required two fourth-reader scans in 3 s | Fixed (commit "item 4 review fixes"): one |
| 4 | agent code review | 3 (medium) `column_counters` included the untimed runs and summed the queries | Fixed: per timed query |
| 4 | agent code review | 4 (low) the settle check left the key tree's level 0 out | Fixed: both trees |
| 4 | agent code review | 5 (low) four copies of the range-matching loop | Fixed: `versions_in` |
| 4 | agent code review | 6 (low) two `--storage` parsers | Fixed: `rizzdb_bench::parse_storage` |
| 4 | agent code review | 7 (low) conditional column block settings in `process_kill` | Fixed: set unconditionally (only column blocks read them) |
| 4 | agent code review | 8 (low) two partial storage asserts | Fixed: one comparison with the expected storage |
| 4 | agent code review | 9 (low) a polling pause | Fixed: one sleep |
| 4 | agent code review | 10 (low) row-tree bytes counted at two install sites | Not changed: flush and compaction installs are the only sites that count run bytes |
| 3a, 3b | agent code review | L3 (low) `candidate()` cloned the slot list per candidate | Fixed: disjoint field borrows |
| 3a, 3b | agent code review | L4 (low) the column-table rule repeated in three planner places | Fixed: `full_scan(def, conjuncts)` |
| 3a, 3b | agent code review | L5 (low) `values_unchecked` indirection in `view.rs` | Fixed: removed; `value_of` kept as the public per-column read |

## Retro

- **What went well.** Decision 1 (column-format blocks inside the LSM) kept the phase at L
  instead of XL: updates, deletes, crash safety, recovery and the 4× run came from 13b
  unchanged, and the work went into the codec, the column scan and the planner. The codec's
  crafted-rule tests (one per rule) and the columnar-scan proptest against the projection of
  `scan` found the subtle bugs early (zone-excluded blocks still participate in the merge; the
  slot check in `read_raw`).
- **What the estimates missed.** The key tree writes about half of the run bytes (estimated
  ≈ 20 %), so write amplification is 4.6–4.7× rather than 3.9× (still within the band); the
  grouped count is slower than the estimate (0.23–0.26 against 0.1–0.2: dictionary Text is
  decoded per value into the group map); the 4× run's heap is about half the estimate (the
  scan does not fill the cache).
- **Process.** Running timed measurements while building other work in the same machine
  contaminated three runs; the reruns cost ≈ 20 minutes. Measurements now run in a separate
  worktree with no builds until they finish.
- **For Phase 16.** Column blocks already record their slot count, which Phase 16's
  `ADD COLUMN` uses; the key tree's share of write amplification is a P2 question (a smaller
  key-tree run format, or merging the trees).
