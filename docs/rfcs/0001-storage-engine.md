# RFC 0001 — Storage engine

- **Status:** Draft (2026-11-02)
- **Authors:** agent draft, for review with the user
- **Inputs:** P0 ([prototype plan](../prototype-plan.md)), ADRs 0001–0012,
  [Phase 7 results](../experiments/phase-7-results.md) and
  [findings F1–F9](../experiments/phase-7-findings.md),
  [P0 review decisions](../p0-review.md#review-decisions-joint-review-2026-11-02)
- **Feeds:** the P1 plan

## 1. Summary

P0 showed that one transactional core with several physical representations is *correct*
(0 divergences across every run, crash recovery 20/20) and, after Phases 7b and 7c, that the
representations *pay off* (V1 confirmed at 5.6×, V2 and V4 confirmed, V3 narrowly missed for
lookups only). It also showed where the P0 design stops scaling: asynchronous maintenance
leaves fresh snapshots uncovered (F5), engine-wide locks give commits a 155 ms p95 (F3), full
checkpoints amplify writes 134× (F6), and the in-memory row store costs 747 B per row (F7).

This RFC does two things:

- **Part I** records the storage design as built in P0: formats, state machines and the
  contracts every representation keeps. It is the reference P1 changes against.
- **Part II** proposes the P1 storage design, following the review decisions:
  1. an **authority interface** that both a paged **row-primary** and a **column-primary**
     partition implement (decision 6), tested against a naive reference and against each
     other (decision 7);
  2. **synchronous** maintenance for cheap representations and **asynchronous** for expensive
     work (decision 2), on structures **readers can use without blocking writers**;
  3. a **lock-hold invariant** measured in CI, incremental GC and checkpoints from snapshots
     (decision 3);
  4. persisted segments, incremental checkpoints and the WAL changes they need;
  5. **columnar query results** (decision 1).

Section 9 lists the open questions that need a decision before the P1 plan.

---

# Part I — P0 as built

## 2. Logical model and identities

- A table is a set of rows identified by `RowId { partition_id: u32, sequence: u64 }`. A
  `RowId` is allocated once, never reused and independent of physical position (README
  invariant 4; ADR 0004). P0 uses partition 0 only.
- Every commit gets the next `Timestamp` (dense, starting at 1). A snapshot is
  `(read_ts, catalog_version)`.
- Visibility: `read(r, T)` is the newest committed version of `r` with `commit_ts <= T`,
  unless it is a tombstone.
- Values: `Int64`, `Float64` (canonical NaN and zero, total order), `Bool`, `Text`, `Json`
  (normalized text); SQL three-valued logic; no implicit casts (ADR 0010).

## 3. Transaction core (ADR 0005, 0006; Phase 2)

- **Snapshot isolation, first-committer-wins.** A transaction reads at its pinned `read_ts`
  and buffers writes privately (net effect per row: insert, update, delete). Every read path
  applies the write-set *overlay*.
- **Commit section** (one mutex, so commit order = WAL order = publication order):
  1. validate: no row the transaction updates or deletes, and no key it inserts, changed
     after `read_ts` (row store lookups);
  2. assign `commit_ts = visible_ts + 1`, append to the WAL and `fsync`;
  3. apply to the row store;
  4. publish: advance `visible_ts` (atomic publication), then push the record to every
     representation's queue.
  An I/O error with an unknown outcome poisons the engine; recovery decides.
- **Snapshot registry and GC.** Pins are counted per timestamp; the horizon is the oldest pin
  (or `visible_ts`). GC drops versions no snapshot at or above the horizon can see, then
  prunes projections and indexes at the same horizon.

## 4. Durability formats (ADR 0002, 0003, 0012; Phase 1)

- **Records:** `Commit { commit_ts, txn_id, catalog_version, mutations }` with full
  after-images (`Put(Row)` or `Delete`), and `Catalog { commit_ts, catalog_version, change }`
  for DDL. Hand-written deterministic little-endian codec; decoding is total.
- **WAL:** segments `wal-{first_commit_ts}.log` with a 16-byte header; frames
  `len | crc32c | payload`; one `fsync` per commit. The reader requires dense timestamps
  across segments, treats an invalid frame at the end of the last segment as a torn tail only
  if no later valid frame exists, and otherwise reports corruption.
- **Checkpoint:** the full latest committed state (`DurableState`) at `checkpoint_ts`, written
  to a temporary file, synced, renamed, directory synced.
- **Manifest:** `MANIFEST-{n}` names the checkpoint with its length and CRC; written after the
  checkpoint is durable. Older checkpoints and WAL segments covered by the checkpoint are
  deleted only after the new manifest is durable.
- **Recovery:** newest valid manifest → load and verify its checkpoint → replay the WAL after
  `checkpoint_ts` → write a checkpoint at the recovered `visible_ts` and a fresh WAL segment →
  clean up orphans. Representations keep only their definitions durable and are rebuilt.
- **Known limitation:** WAL payloads are not masked, so a torn frame could in principle
  contain bytes that form another valid frame (deferred to P1 with the user's agreement).

## 5. Representations (ADR 0007, 0008, 0009; Phases 3–5, 7b, 7c)

**Shared contract** (`Representation`: `coverage`, `apply`, `prune`): a representation holds
committed data only, identifies rows by `RowId`, answers only snapshots inside its coverage
`[lower, complete_through]` (otherwise `NotCovered`), and receives records in dense commit
order, so `complete_through` is a contiguous prefix.

- **Row store (authoritative):** per table `RowId → version chain` and `key → set of RowIds`
  (a key can belong to a deleted row and a new one at once); applied synchronously in the
  commit section; coverage `[GC horizon, applied_through]`. A `DurableState` mirror of latest
  rows is the checkpoint source.
- **Column projection (derived):** an immutable **segment** of the rows visible at `T0`
  (blocks of 1 024 rows; `Int64` frame-of-reference bit-packing, `Text` sorted dictionary
  with bit-packed codes, zone maps per block and column) plus a **delta** of versions after
  `T0`, stored in typed columns (text as codes over the segment's dictionary; Phase 7c). A
  read at `T` merges by `RowId`: own writes, then the newest delta version in `(T0, T]`, then
  the segment. **Compaction** builds a new segment at a pinned `T0'` without locks and swaps
  it in briefly; GC prunes delta versions below the horizon but keeps the one visible there.
  Fed asynchronously from a bounded queue; an overflow disconnects and rebuilds.
- **Bitmap index (derived):** `value → Roaring bitmap of RowId.sequence`. Bits are only added
  by the pump; a two-step prune removes bits no retained version holds. **Superset
  invariant:** every visible row has its bit at every covered snapshot. **Dirty set** (Phase
  7c, ADR 0008 amendment): rows touched since their last settling prune; outside it, a bit is
  set iff the visible value matches, so only dirty candidates are rechecked. Counts come from
  cardinalities; columns come from a covering projection.

## 6. Query path (Phase 6, 7b)

Builder API (no SQL yet) → binder → rule-based planner (pk equality → row point lookup;
indexed equality → index; projection with every needed column → column scan with zone-map
pushdown; else row scan) → vectorized execution over `Batch` (typed columns, `Dict` text,
selection vectors, typed grouping) → `ResultSet` of rows. No plan-time coverage check: a
forced path returns `NotCovered`, the automatic path falls back to the row store. An exact
index scan drops the conjunct it answered.

---

# Part II — Proposed P1 design

## 7. Goals and non-goals

**Goals (P1):**

1. Data larger than memory: a paged authoritative store.
2. Row-primary and column-primary partitions behind one authority interface.
3. Fresh snapshots always covered by cheap representations.
4. Commit p99 bounded by an invariant measured in CI.
5. Write amplification proportional to change, not to database size.
6. Representations persisted, so recovery does not rebuild them from scratch.
7. Columnar query results.

**Non-goals (P1):** distribution and replication, SQL parser and PostgreSQL wire protocol
(they consume columnar results later), serializable isolation, cost-based planning (beyond
what representation choice needs), approximate indexes.

## 8. Design

### 8.1 Authority interface

Every table partition has exactly one **authority**, chosen at creation
(`storage = 'row' | 'columnar'`). Everything that today names the row store goes through it:

```rust
/// The authoritative state of one partition (sketch; async I/O and errors elided).
trait Authority {
    /// Commit validation: did `row` get a version after `ts`? Did any row holding `key`?
    fn changed_after(&self, row: RowId, ts: Timestamp) -> bool;
    fn key_changed_after(&self, key: &Value, ts: Timestamp) -> bool;
    /// Synchronous apply inside the commit section (records in dense commit order).
    fn apply(&mut self, record: &CommitRecord);
    /// Reads at any snapshot in `[lower, visible_ts]`; never `NotCovered` above `lower`.
    fn scan(&self, ts: Timestamp, columns: &[ColumnId], filter: Option<&Predicate>) -> BatchStream;
    fn fetch(&self, ts: Timestamp, rows: &[RowId], columns: &[ColumnId]) -> Batch;
    fn get_by_key(&self, ts: Timestamp, key: &Value) -> Option<(RowId, Row)>;
    /// Durability: write a checkpoint of the state visible at a pinned `ts` without holding
    /// the commit section; restore from it.
    fn checkpoint(&self, ts: Timestamp, out: &mut CheckpointWriter) -> Result<CheckpointRef>;
    fn restore(input: CheckpointReader) -> Result<Self> where Self: Sized;
    /// GC at `horizon`.
    fn prune(&mut self, horizon: Timestamp);
}
```

- The commit protocol (section 3) does not change: validation asks the authority, the WAL
  stays the source of truth, publication stays atomic.
- Representation builds read `Authority::scan` at a pinned snapshot instead of
  `store.committed_at`. The query fallback on `NotCovered` goes to the authority.
- **Reference implementation** (decision 7): the P0 version map, behind the same trait, with
  a configuration switch to run an engine on it. Row-primary and column-primary authorities
  are tested against it and against each other with the same histories (differential), plus
  the crash loop for each.

### 8.2 Row-primary paged store

- **Structure: B+tree or LSM** (open question 1). Either keeps MVCC versions per `RowId`; the
  key index maps a key to its current `RowId` and keeps the rare older owners of a reused key
  in a side structure, not in a set per key (F7: the set cost ~190 B per row).
- **Versions:** newest version in place, older versions in an undo area referenced from it
  (InnoDB style), so scans of the latest snapshot read one version per row; GC reclaims undo
  space below the horizon. (Alternative: version chains in pages, PostgreSQL style.)
- **Buffer pool** with page-level latches held only for a page operation (never across a
  table walk; section 8.5).
- **Checkpoints:** dirty pages written in the background; a checkpoint is a consistent set of
  pages at a pinned snapshot plus the manifest switch, so its cost follows the change, not the
  database size (F6).

### 8.3 Column-primary partitions (decision 6)

A column-primary partition is a sequence of **persisted segments** plus a **delta**; there is
no row copy.

- **Writes:** the commit applies its mutations to the delta synchronously (section 8.4).
  Deletes and updates of segment rows are recorded as delta tombstones and, at compaction, as
  a per-segment **delete bitmap**.
- **Durability:** the delta itself is not persisted separately; recovery loads the persisted
  segments named by the manifest and replays the WAL after their checkpoint timestamp into
  the delta. The WAL stays the source of truth; the delta stays its readable form.
- **Conflict checks:** a primary-key index (`key → RowId`, persisted with the segments) and
  the delta's per-row latest commit timestamp answer `changed_after` and `key_changed_after`;
  for segment rows the answer is "not after the segment's `T0`".
- **Compaction is durability-critical:** a new segment is written as a new file, synced, and
  becomes visible only through a manifest switch; the old segment is deleted after the
  manifest is durable. A crash before the switch leaves the old segment authoritative.
- **Point reads and updates** cost more than in a row partition: a key lookup goes through the
  key index to a segment position (or the delta). That is the accepted trade-off for tables
  that are mostly appended and scanned.
- **Order of work** (open question 3): append-only tables first (no updates or deletes: no
  delete bitmaps, no row conflicts, only key uniqueness), then full updates.

### 8.4 Synchronous and asynchronous maintenance (decision 2)

Each representation declares a maintenance mode:

- **Synchronous** (column delta, bitmap bits): applied in the commit section after the
  authority and before publication. Coverage upper bound = `visible_ts` always; no queue, no
  disconnect, no rebuild on overflow. Measured cost: ~190 ns per row for the delta against a
  760 µs median commit.
- **Asynchronous** (segment builds, compaction, index rebuilds, future full-text and vector
  indexes, remote replicas): fed from the change stream as today, with coverage. For queries
  on asynchronous representations the default is a **bounded wait for coverage**, then the
  authority; **bounded staleness** is an explicit opt-in per query (later).

**Prerequisite: readers never block the synchronous apply.**

- *Delta:* append-only per segment generation. Each version carries its commit timestamp;
  a reader takes the delta's current length (an atomic) and reads entries with
  `commit_ts <= read_ts` up to it. The writer only appends. Pruning and compaction create a
  new generation and swap a pointer; readers keep the generation they started with (epoch or
  `Arc`-based reclamation).
- *Bitmaps:* copy-on-write per Roaring container (65 536 rows), not per index: a commit that
  sets a bit clones at most one small container held by a reader.
- *Dirty set:* the same structure as the bitmaps.

### 8.5 Locks and latency (decision 3)

- **Instrumentation first:** hold-time histograms per lock and per latch class, and a latency
  run that attributes the commit tail to locks.
- **Invariant:** no operation outside the commit section holds a lock or latch the commit
  waits for longer than `X` ms (open question 4 sets `X`; e.g. 1 ms). Checked in CI by a
  latency run.
- **Incremental GC:** the authority keeps a list of rows changed since the last GC pass; GC
  visits only those, in bounded batches.
- **Checkpoints from a pinned snapshot** outside the commit section (section 8.2 and 8.3);
  the `DurableState` mirror is removed.
- **Index rechecks and scans** read under page latches or immutable segment data, never
  under an engine-wide lock.

### 8.6 Persisted representations and the WAL

- **Persisted secondary representations:** projection segments (for row-primary tables) and
  index bitmaps are written as files at a `checkpoint_ts` and named in the manifest. Recovery
  loads them and replays the WAL after their timestamp, instead of rebuilding.
- **WAL retention:** a WAL segment may be deleted only when every persisted component named in
  the manifest (authority checkpoint and each persisted representation) has a checkpoint at
  or after its last record. A representation that falls far behind can opt out of retention
  (it is then rebuilt after recovery) so it never pins the WAL indefinitely.
- **WAL format version 2:** payload masking (open question 6 picks the scheme), so a torn
  frame cannot contain another valid frame; the reader keeps accepting version 1 segments.
- **Checkpoint frequency** follows WAL volume, not wall time (F6).

### 8.7 Columnar query results (decision 1)

`ResultSet` becomes a stream of `Batch`es plus column metadata; rows are assembled only at an
API boundary that needs them (the builder API's row iterator; later the PostgreSQL wire
protocol, which sends rows in batches). The reference evaluator produces the same batches.
V3 is re-run with the Phase 7 method and threshold after this change.

### 8.8 Schema evolution against segments

`ALTER TABLE ADD COLUMN` with a default needs no segment rewrite: segments record their
schema version and a missing column reads as its default. Type changes and drops are out of
P1 (open question 8).

## 9. Open questions (for the user)

1. **B+tree or LSM** for the paged row-primary store? (README open question 1.)
2. **Version storage:** newest-in-place with an undo area, or version chains in pages?
3. **Column-primary scope in P1:** append-only tables first and full updates in a later phase,
   or both in P1?
4. **Lock-hold bound `X`** for the invariant, and on which workload it is checked in CI.
5. **Delta and bitmap concurrency:** epoch-based reclamation (a crate such as
   `crossbeam-epoch`) or `Arc`-swapped generations written in-house?
6. **WAL masking scheme:** XOR with a per-segment random salt, a per-frame sequence in the
   header, or both?
7. **Persisted representations:** persist projections and indexes in P1, or keep rebuilding
   them and persist only column-primary segments?
8. **Schema evolution scope:** add-column only in P1?
9. **Storage I/O:** keep `SimVfs` for tests and add a real file system adapter with direct
   I/O, or buffered I/O first?

## 10. Alternatives considered

- **Keep everything in memory and only shrink it** (compact rows, no mirror): addresses F7 but
  not data larger than memory or F6; rejected as the P1 goal (review decision 4).
- **Asynchronous maintenance with a gap overlay** (review question 2, variant C): keeps
  representations decoupled but makes every query merge recent commits in every
  representation; rejected in favour of synchronous cheap maintenance.
- **Column-primary as a later phase** behind a generic interface (the agent's recommendation
  at the review): lower risk; the user chose column-primary as a P1 goal, so this RFC orders
  the work instead (section 11).
- **Concurrent data structures throughout** (lock-free version maps): large rewrite; the
  paged store replaces these structures anyway (review question 3, variant C).

## 11. Proposed P1 order (input to the P1 plan)

1. **Authority interface and reference implementation**; the P0 store behind it; lock-hold
   instrumentation; differential tests through the interface.
2. **Columnar query results**; V3 re-run.
3. **Synchronous maintenance** on non-blocking delta and bitmaps; fresh-snapshot coverage;
   F5 closed.
4. **Paged row-primary store** (after question 1), checkpoints from snapshots, incremental GC,
   lock invariant in CI.
5. **WAL format v2** (masking), WAL retention rules, persisted representations.
6. **Column-primary partitions** (scope per question 3), differential against row-primary.
7. **Measurements:** V1–V4 again plus commit p99 under the invariant, write amplification, and
   recovery time with persisted representations.

Each step ends with the full definition of done, an agent code review and, for 1, 4, 5 and 6,
a crash-loop run.
