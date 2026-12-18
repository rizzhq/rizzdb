---
id: ADR-0014
title: "LSM tree for the row-primary store"
status: accepted
created: 2026-11-02
amended-by: [ADR-0025, ADR-0029, ADR-0034, ADR-0036, ADR-0037]
issues: [ISS-0145, ISS-mgeg, ISS-0043, ISS-0051, ISS-6xww, ISS-eb22, ISS-mbzj]
---

# ADR-0014 — LSM tree for the row-primary store

- **Status:** Accepted (2026-11-03, with the Phase 13b spec, amendments below)
- **Audit (2026-11-26):** Amended by ADR-0025, ADR-0029, ADR-0034, ADR-0036, ADR-0037. The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 section 8.2, question 1)
- **Related:** ADR-0002, ADR-0013, ADR-0015, ADR-0018; README open question 1

## Context

The row-primary authority must hold data larger than memory. A B+tree with background page
flushing needs physical page logging (amending ADR-0002); copy-on-write pages amplify random
writes; an LSM keeps the logical WAL sufficient and has the same shape as the column-primary
design (immutable files + in-memory part + manifest + compaction). Decided with the user
2026-11-02 after comparing expected OLTP costs (short ranges about 1.5–3× slower than a
B+tree, writes as fast or faster).

## Decision

- The row-primary store is an **LSM tree implemented in RizzDB** (no embedded library: ADR
  0001's reason, owning and simulating recovery, holds).
- **Memtable** = the in-memory part, applied synchronously in the commit section, readable
  without blocking (ADR-0016).
- **Runs** = immutable sorted files of entries keyed by `(RowId, commit_ts)` holding the row
  image or a tombstone, with a Bloom filter and a block index each, named in the manifest
  (ADR-0018). A memtable flush is a checkpoint of this component.
- **Versions are entries:** a read at `T` takes, per `RowId`, the newest entry with
  `commit_ts <= T` across memtable and runs. Compaction drops an entry if a newer entry of the
  same row has `commit_ts <=` the version horizon (ADR-0017). It drops a tombstone only if its
  `commit_ts <=` the version horizon, it is the newest entry of its row at or below the horizon,
  and no run outside the compaction holds older entries of that row.
- **Key index** = a second LSM of `key → (RowId, commit_ts)` entries, versioned the same way
  (no set of `RowId`s per key; F7), one instance per table, part of the table's authority
  component (same checkpoint timestamp).
- **Primary-key ranges** are a key-index range scan plus one `RowId` lookup per row in the row
  LSM (runs are ordered by `RowId`, not by key). Keys that grow with insertion order keep
  `RowId` order close to key order, which keeps these lookups local.
- **Compaction** works in bounded steps (ADR-0019), writes new runs, syncs them and installs
  them through the checkpointer's manifest switch.
- Read mitigations: Bloom filters, a decoded-block cache (ADR-0018 I/O), a small level 0.

## Alternatives considered

- **B+tree with page logging:** best point reads; amends ADR-0002 and adds a second durability
  model.
- **B+tree with copy-on-write pages:** simple recovery; high write amplification, one writer.
- **Embedded LSM library (RocksDB, fjall):** fastest start; recovery we cannot own or simulate.

## Consequences

- One durability model for both authorities: files in the manifest plus logical WAL replay.
- Point reads and short ranges cost more than in a B+tree. Key ranges cost an extra lookup per
  row on top (above); the public "1.5–3×" figure for short ranges is for key-ordered LSMs and
  does not cover this. Phase 13 measures point reads, `RowId` ranges and key ranges against the
  P0 store; Phase 17 against a B+tree library baseline.
- Compaction must respect the lock-hold invariant to avoid latency spikes.

## Amendments (Phase 13b spec, 2026-11-03)

Accepted with these clarifications ([Phase 13b spec](../archive/phases/phase-13b-lsm-row-store.md)):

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

### Amendment note (agent code review of 13b item 6, 2026-11-03)

12. **A stalled helper may checkpoint.** Without an executor, a table without a manifest entry
    accumulates uninstalled level-0 runs (and keeps its WAL) until a checkpoint names them. When a
    stalled committer's help leaves its table with `l0_stop` uninstalled runs, the helper runs
    the checkpoint itself (it holds no lock: `Txn::prepare`, before the commit mutex). This
    deviates from the 13b spec's round-3 rule "a help call never runs a checkpoint inside
    `commit()`"; it happens at most once per `l0_stop` flushes, and the help-path tail it adds is
    reported with the Phase 13 measurements (decided by agent judgment, delegated 2026-11-02).
    Its cost is a **full engine checkpoint** (every dirty table: LSM flushes, and in a mixed
    database the full-state files of dirty reference tables), not one table's install. The
    helper only tries the checkpoint-run mutex: while a checkpoint runs (also on the helper's own
    thread, a checkpoint hook's commit) it skips and waits for storage progress, and it re-checks
    the `l0_stop` rule under the mutex (agent code review of 13b item 7, 2026-11-03).

### Amendment note (Phase 13b work item 9, 2026-11-03)

Item 8 measured write amplification 43–45× the WAL-only figure in the L1 run (P1 exit criterion
5: at most 10×). 90–96 % of the run bytes were level-0 compactions rewriting the whole L1 of a
tree after small flushes. Decided by agent judgment (delegated 2026-11-02), specified in the
[Phase 13b spec](../archive/phases/phase-13b-lsm-row-store.md) ("Write amplification with checkpoints"):

13. **Engine checkpoints do not force the flush of a small LSM memtable.** The WAL keeps it: the
    table's `replay_from` stays at its newest flushed freeze point and the checkpoint carries the
    entry forward unchanged. A checkpoint freezes the memtable only for a table without a
    manifest entry, before the storage starts (recovery's re-persist), with uninstalled runs, or
    when the table holds back `checkpoint_wal_bytes / 2` of WAL (measured from where its
    `replay_from` stands; with the checkpoint task the WAL memtables hold back stays below `1.5 ×
    checkpoint_wal_bytes` plus a segment; the 60-s age rule is unchanged);
    `Engine::checkpoint_flushing()` flushes every memtable. This narrows the Decision's "a
    memtable flush is a checkpoint of this component" ("Runs"): a flush is still the only thing
    that raises an LSM table's `replay_from` past data, but an engine checkpoint is no longer
    always a flush (ADR-0018 amendment note). Known limitation: at low write rates the 60-s
    flushes stay small, so write amplification still follows the L1 size there (Phase 17).
14. **No level-0 tombstone push-down under write traffic.** GC picking pushes level 0 down only
    while the table's memtables are empty or when the push-down is a trivial move (amendment 4's
    GC compactions); under traffic the
    level-0 score takes it down, at most `l0_trigger − 1` flushes later. The drop rule, its
    base-level check and GC termination without writes are unchanged. *Refined by the code review
    of Phase 13b item 9 (M1):* traffic is per tree (the tree's part of the memtables holds
    entries), and "at most `l0_trigger − 1` flushes" counts the tree's own flushes; a tree
    without flushes has no traffic and is pushed down as before.

### Amendment note (code review of Phase 14 item 5b, 2026-11-04)

Amendment 12's helper checkpoint is a full engine checkpoint, so since Phase 14 it would also
write the files of changed projections and indexes (0.3–0.6 s per million projected rows)
inside `commit()`. Decided by agent judgment (delegated 2026-11-02), specified in the [Phase 14
spec](../archive/phases/phase-14-persisted-representations.md) ("Checkpoint decisions"): a helper's
checkpoint never writes a representation file; it keeps a persisted entry (which keeps holding
the WAL after it) or turns the representation `rebuild-required`, and the next regular
checkpoint writes it. Since the code review of Phase 14 item 6 (M1, L5) the kept entry may be of
an earlier incarnation, and the keep is capped: an entry holding back at least `2 ×
max(checkpoint_wal_bytes / 2, F)` of WAL is turned `rebuild-required`, so help checkpoints
without an executor never let a representation hold the WAL without limit. The helper's cost is then the
table part of the checkpoint, as before Phase 14.

### Amendment note (Phase 15 spec, 2026-11-13)

Run header byte 17 (the first padding byte) is the **block format**: 0 entries (every 13b run),
1 columns (the row tree of a column-primary table, ADR-0015). Footer bytes 24–28 (reserved, zero
in 13b) hold the length of a column run's **zone block**, which lies between the properties and
the footer and is covered by `meta_crc`. The key tree stays in the entries format. A cached
column block keeps its raw bytes and materializes rows lazily after a whole-block check at
insert; its charge is fixed at insert as an upper bound (Phase 15 spec, decision 9).

### Amendment note (Phase 26 item 26a/4, 2026-11-23; ADR-0037)

[ADR-0037](0037-change-driven-storage-policy.md) amends decisions 4 and 9 ([Phase 26
spec](../archive/phases/phase-26-operations-base.md), "Freeze and level-0 rules"):

- **Decision 4, level-0 compaction.** Level 0 is merged into level 1 by bytes: when level 1
  holds nothing under its key hull, or with at least `l0_trigger` runs once `bytes(L0) ×
  l0_overlap_ratio` reaches the overlapping level-1 bytes (default ratio 2, set by the phase's
  pre-registered selection). Below that, a tiered group of at least `l0_trigger` similar runs
  (largest at most 4 × smallest) is merged into one level-0 run, and at `l0_stop − 2` runs the
  adjacent pair with the smallest sum is; intra-L0 outputs are never split. Level-0 push-downs
  of tombstones happen with that byte rule's merge or when the tree is idle by volume, within a
  cost limit. `l0_stop` and the stall are unchanged; the run-count trigger is gone.
- **Decision 9, flushes.** The 60 s age rule is deleted: memtables are frozen when full, by the
  budget rule, or once `checkpoint_wal_bytes` of WAL was appended since their first entry (the
  WAL-retention rule). No storage decision reads the clock.

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- A table has one more tree per ordered index, besides the row and key trees (ADR-0029 decisions 1–2).
- Keys are memcomparable `Key`s with an 8-byte `RowId` (ADR-0025).
- The L0 run-count trigger and the 60 s age flush are replaced by a byte rule with `l0_overlap_ratio` and tiered intra-L0 merges, with no clock (ADR-0037).
- A compaction installs by an appended manifest edit, not a manifest switch (ADR-0036 decision 2).
- Column block format 1 is refused; format 2 uses row groups (ADR-0034 decision 1).

### 2026-12-07, ISS-0136

Amends decision 3 (4 KiB uncompressed entries blocks): entries-format runs (`Tree::Rows`,
`Tree::Keys`, `Tree::Index`) now write **format 3** (`header[17] = 3`) by default with a
16 KiB target uncompressed block size (`DEFAULT_BLOCK_BYTES = 16_384`), key prefix compression
with restart points every 16 entries, LEB128 varints for lengths, timestamps, and key-tree
owners (omitting the redundant 8-byte owner value on ordered-index puts, which equals the key's
last 8 big-endian bytes per ADR-0029 decision 2), and optional LZ4 block compression (flagged
by bit 31 of the block trailer's `count` field; stored uncompressed when LZ4 does not save at
least 4 bytes). `RunHandle` continues to open legacy format 0 runs (`header[17] = 0`) without
migration, and decoded blocks stay in the existing `Block` layout inside `BlockCache` so warm
point reads incur no decompression cost.

### 2026-12-09, ISS-0145

Extends the Format 3 amendment for key-form runs (`Tree::Keys` and `Tree::Index`): `RunWriter`
now writes **format 4** (`header[17] = 4`, `ENTRIES_DELTA_FORMAT`) when `BlockCompression::Lz4`
is enabled on `Tree::Keys` or `Tree::Index` (row-tree entries runs continue writing format 3).
Inside each LZ4-framed block, `Tree::Index` prefix-compresses only the index tuple prefix (before
its trailing 8-byte `RowId` suffix) and encodes both the 8-byte `RowId` owner and `commit_ts` as
zigzag-delta varints from the previous entry (`Tree::Keys` prefix-compresses the primary key and
zigzag-delta-encodes `commit_ts` and the 8-byte owner). `RunHandle` continues to open format 0
and format 3 runs unchanged alongside format 4.

### 2026-12-10, ISS-mgeg

Format-4 runs (`header[17] = 4`, `ENTRIES_DELTA_FORMAT`) now store a non-zero `CRC32C` of
`header[0..28]` (`max(1, crc32c)`) in the formerly reserved `header[28..32]` bytes (verified at
`RunHandle::open`), while formats 0, 2, and 3 continue to require zero padding `[0; 4]`. Because
`4` (`0b100`) and legacy format `0` (`0b000`) are Hamming distance 1 apart on bit 2 of byte 17,
the non-zero header CRC guarantees that every single-bit flip in `header[0..32]` — including
`4 <-> 0` — is rejected immediately at open (`every_bit_flip_is_rejected`).

### 2026-12-10, ISS-0043

Refines `LsmConfig::memory_budget` accounting across `rizzdb-lsm` and `rizzdb-txn`:
- **Explicit `KeyLog`, backfill, and `DropTable` memtable accounting:** `KeyLogRoot::heap_bytes()` now includes arena chunk pointer slices and `KeyRun` header/pointer tables; `StorageCounters::key_log_total` (`LsmStats::key_log_bytes`) tracks primary and secondary `KeyLog` memtables plus active online ordered-index backfill sort buffers (`BackfillCharge`); and `Drop for LsmAuthority` releases remaining `memtable_bytes`, `key_log_bytes`, and `Version` metadata bytes when dropped tables are reaped or the engine drops.
- **Unified resident-structure pressure (`memory_budget / 4` share):** `ConflictTable::heap_bytes()` (`O(1)` incremental, `LsmStats::conflict_bytes`), published bitmap `IndexRoot` + writer tables + `FtsStore` + `JsonBitmapStore` (`LsmStats::index_bytes`, `RepresentationBytes::{fts, json_bitmap}`), and published `Version` metadata share the remaining `memory_budget / 4` alongside `BlockCache` (`memory_budget / 2`) and `write_buffer_bytes` (`memory_budget / 4`). When resident bytes exceed `memory_budget / 4`, `EngineInner::reconcile_memory_budget` dynamically shrinks `BlockCache::set_effective_capacity` (evicting excess cached blocks immediately outside `CommitSection`) and spills any remaining overage into `effective_write_buffer_bytes` (floored at `memtable_bytes()`, stalling only when flushable table memtables are non-empty), while `ConflictTable::prune` scales its batch 4× above `memory_budget / 16`.

### 2026-12-10, ISS-0051

Adds a proportional writer slowdown stage ahead of hard write stalls (`WriteStalled`) and prioritizes
pressured secondary trees during compaction stepping:
- **Proportional slowdown (`LsmConfig::l0_slowdown` = `8`, `slowdown_max_delay` = `2 ms`):** Before entering the full stall loop (`l0_stop`, `max_frozen`, or `> effective_write_buffer_bytes`), `EngineInner::admit_storage` detects slowdown pressure when any compactable tree of the target table has L0 runs in `[effective_l0_slowdown, l0_stop)` with an eligible `ADR-0037` `level0_rule` compaction, when `frozen + 1 == max_frozen` (`max_frozen >= 2`) with `active_bytes >= memtable_bytes() / 2`, or when engine-wide non-corrupt memtable + backfill bytes exceed `3 / 4` of `effective_write_buffer_bytes`. On slowdown, `admit_storage` increments `LsmStats::slowdowns`, wakes the pressured table's `StorageTask`, and — when concurrent background workers are active and a non-blocking `try_lock` check confirms the target job is not parked in error backoff — paces the writer proportionally up to `slowdown_max_delay` on `StorageProgress` via the `Clock` seam (waking early as soon as background progress clears the slowdown, and recording simulated/wall time in `LsmStats::slowdown_nanos`).
- **Compaction tree priority (`LsmAuthority::compaction_trees`, `StorageView::l0_full`):** `storage_step_inner` steps trees ordered by L0 pressure tier (`>= l0_stop`, then `>= effective_l0_slowdown`, then `>= l0_trigger`, sorted by L0 run count descending and tie-broken by tree list order) rather than fixed `[Rows, Keys, Index..]` order, preventing deep `L1+` compactions on `Tree::Rows` from starving stalled or slowed secondary/key trees.

### 2026-12-13, ISS-6xww

Brings the primary-key row cache (`LsmConfig::row_cache_bytes`, default `32 MiB`) inside `LsmConfig::memory_budget` and `EngineInner::reconcile_memory_budget`:
- **Engine-wide shared `RowCache`:** Instead of allocating an independent `row_cache_bytes` cache per table (which multiplied memory by table count outside `memory_budget`), `LsmEnv` owns one shared 16-shard `RowCache` carved out of the `memory_budget / 2` cache share (`effective_row_cache_bytes = row_cache_bytes.min(cache_bytes() / 2)`, `block_cache_bytes = cache_bytes() - effective_row_cache_bytes`). Each `LsmAuthority` holds a `TableRowCache` view scoping keys by `[table_id_le: 4][pk_bytes]` with per-table atomic entry tracking (preserving the loom-verified Dekker handshake and O(1) cold-table skips) and clears its table's entries on `Drop`.
- **Unified cache reconciliation:** When resident non-cache structures exceed `memory_budget / 4`, `EngineInner::reconcile_memory_budget` dynamically shrinks and immediately evicts both `RowCache::set_effective_capacity` and `BlockCache::set_effective_capacity` so their combined capacity stays within `cache_bytes().saturating_sub(overage)`.

### 2026-12-18, ISS-eb22

Amends the pinned run-metadata design ("the index, filter and properties stay in a `RunHandle`"): when a `RunHandle` is attached to a `BlockCache` via `with_cache`, it drops its pinned block index, Bloom filter, and format-2 group directory (`metadata_bytes()` becomes O(1) constant bytes per run: `RunProps` plus a fixed `RunMetaLoc` descriptor holding each section's file offset, length, and CRC32C). On demand, `RunHandle` reads the block index, Bloom filter, and group directory through `BlockCache` (`Entry::Meta`, keyed under disjoint reserved `part` tags `META_PART_INDEX`, `META_PART_FILTER`, and `META_PART_DIR`), sharing the same sharded LRU and `MemoryClass::Cache` slot as data blocks and chunks so run metadata evicts cleanly under tight memory budgets instead of growing linearly with data size. Every cache-miss reload verifies length and per-section CRC32C before decoding, isolated cursors and uncached batch reads (`fill_cache == false`) peek without inserting, and `Drop for RunHandle` evicts all cached data and metadata entries of the retired file in memory (`BlockCache::evict_all_of_file`) with zero disk I/O. Standalone cache-less handles keep their metadata pinned as before.

### 2026-12-18, ISS-mbzj

Per [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md), `Tree::Keys` is retired: keyed tables store their primary key in a catalog-owned ordered unique index tree (`Tree::Index(primary_key_index)`) using the same format-3/4 index run layout, prefix Bloom filters, and `prefix_probe` / `multi_prefix_probe` lookup path as secondary ordered unique indexes, while preserving the shared `RowCache` for primary-key lookups.
