# RFC 0001 — Storage engine

> **Historical document.** This RFC was accepted on 2026-11-02, before P1, and is not kept up
> to date. Its decisions were recorded as ADR-0013–ADR-0021, with this present status in the
> [ADR index](../../adr/README.md):
>
> - [0013](../../adr/0013-authority-interface-and-table-storage.md) Authority interface and per-table storage: Accepted; superseded in part by ADR-0024; amended by ADR-0025
> - [0014](../../adr/0014-lsm-row-store.md) LSM tree for the row-primary store: Accepted; amended by ADR-0025, ADR-0029, ADR-0034, ADR-0036, ADR-0037
> - [0015](../../adr/0015-column-primary-tables.md) Column-primary tables: Accepted (Phase 15; rewritten before acceptance); amended by ADR-0024, ADR-0034
> - [0016](../../adr/0016-synchronous-maintenance-and-non-blocking-reads.md) Synchronous maintenance of cheap representations and non-blocking reads: Accepted (Phase 11); amended by ADR-0023, ADR-0024, ADR-0029, ADR-0030, ADR-0035
> - [0017](../../adr/0017-conflict-table-and-two-horizons.md) Recent-change table for conflicts, and two horizons: Accepted (table part, Phase 8; horizons and pin policy, Phase 10); amended by ADR-0023, ADR-0025, ADR-0029, ADR-0037
> - [0018](../../adr/0018-wal-v2-manifest-v2-and-io.md) WAL format 2, manifest v2 and storage I/O: Accepted; superseded in part by ADR-0023, ADR-0036; amended by ADR-0029, ADR-0035, ADR-0038
> - [0019](../../adr/0019-lock-hold-invariant.md) Lock-hold invariant: Accepted (Phase 10); amended by ADR-0034, ADR-0035
> - [0020](../../adr/0020-stable-column-ids-and-schema-evolution.md) Stable column identifiers and schema evolution: Accepted (identity part Phase 8, DDL part Phase 16); amended by ADR-0025, ADR-0027, ADR-0030, ADR-0035
> - [0021](../../adr/0021-columnar-query-results.md) Columnar query results: Accepted
>
> Section-level details are superseded where those ADRs and later ones say so. Among them:
> section 8.1's single authority trait and "every commit reaches every authority" (ADR-0024
> supersedes these two rules of ADR-0013); section 8.3's column block format (ADR-0034 no longer
> writes the Phase 15 blocks); section 8.6's WAL format 2 (ADR-0018, amendments of 2026-11-26: formats
> 1–5 are refused; ADR-0023 decision 5 added `synced_through`) and full-snapshot manifest v2
> (ADR-0036 replaces it with an edit log; ADR-0018's header: superseded in part); and the column
> projection of sections 5 and 8.6 (ADR-0035 removes projections and supersedes ADR-0007). The
> [README](../../../README.md) and the [ADR index](../../adr/README.md) are current.

- **Status:** Accepted (2026-11-02; revision 4; agent review rounds 1 and 2 resolved, section 12; all open questions decided with the user, section 9). Decisions recorded as ADR-0013–ADR-0021.
- **Authors:** agent draft, for review with the user
- **Inputs:** P0 ([prototype plan](../prototype-plan.md)), ADR-0001–ADR-0012,
  [Phase 7 results](../experiments/phase-7-results.md) and
  [findings F1–F9](../experiments/phase-7-findings.md),
  [P0 review decisions](../p0-review.md#review-decisions-joint-review-2026-11-02)
- **Feeds:** the P1 plan

## 1. Summary

P0 showed that one transactional core with several physical representations is *correct*
(0 divergences across every run, crash recovery 20/20) and, after Phases 7b and 7c, that the
representations *pay off* (V1 confirmed at 5.6×, V2 and V4 confirmed, V3 narrowly missed for
lookups only). It also showed where the P0 design stops scaling: asynchronous maintenance
leaves fresh snapshots uncovered (F5), engine-wide locks give commits a 155 ms p95 (F3), one
maintenance task serializes all representations (F4), full checkpoints amplify writes 134×
(F6), and the in-memory row store costs 747 B per row (F7).

- **Part I** records the storage design as built in P0, with its state machines. It is the
  reference P1 changes against.
- **Part II** proposes the P1 design, following the review decisions: an **authority
  interface** implemented by a paged **row-primary** and a **column-primary** partition
  (decision 6), tested against a reference and each other (decision 7); **synchronous**
  maintenance of cheap representations on structures **readers use without blocking
  writers**, asynchronous for the rest (decision 2); a **lock-hold invariant** (decision 3);
  persisted representations, a component manifest and WAL format 2; **columnar results**
  (decision 1).

Section 9 lists the open questions for the user; section 11 the proposed P1 order.

---

# Part I — P0 as built

## 2. Logical model and identities

- Rows are identified by `RowId { partition_id: u32, sequence: u64 }`, allocated once, never
  reused, independent of physical position (README invariant 4; ADR-0004). P0 uses partition
  0 only; each table keeps a `next_sequence` high-water mark.
- Every commit gets the next `Timestamp` (dense, from 1). A snapshot is
  `(read_ts, catalog_version)`. `read(r, T)` is the newest committed version of `r` with
  `commit_ts <= T`, unless it is a tombstone.
- Values: `Int64`, `Float64` (canonical NaN and zero, total order), `Bool`, `Text`, `Json`
  (normalized text); SQL three-valued logic; no implicit casts (ADR-0010).

## 3. Transaction core (ADR-0003, ADR-0005, ADR-0006; Phase 2)

- **Snapshot isolation, first-committer-wins.** A transaction reads at its pinned `read_ts` and
  buffers its writes privately (net effect per row). Every read path applies this write-set
  *overlay*.
- **Commit state machine** (one commit mutex, so commit order = WAL order = publication
  order; `txn.rs` `commit_traced`, `store.rs` `apply_and_publish`):
  1. *Validate* under the row store's read lock: no row the transaction updates or deletes,
     and no key it inserts, has a version after `read_ts`.
  2. *Durable:* `commit_ts = visible_ts + 1`; `Durable::commit` validates the record against
     `DurableState`, appends it to the WAL, `fsync`s, then applies it to `DurableState`.
  3. *Apply* to the row store under its write lock.
  4. *Push* the record to every representation's queue (`before_publish`).
  5. *Publish:* store `visible_ts = commit_ts` (Release). A snapshot that can see the commit
     therefore finds its record already queued.
  An I/O error with an unknown outcome poisons the engine; recovery decides. A panic between
  the WAL write and publication also poisons it (ADR-0003 drop guard).
- **Registry and GC.** Pins are counted per timestamp; the horizon is the oldest pin (or
  `visible_ts`). GC walks every version chain under the row store's write lock, then prunes
  projections and indexes at the same horizon (F3).

## 4. Durability (ADR-0002, ADR-0012; Phase 1)

- **Records:** `Commit { commit_ts, txn_id, catalog_version, mutations }` with full
  after-images (`Put(Row)` or `Delete`); `Catalog { commit_ts, catalog_version, change }` for
  DDL. Hand-written deterministic little-endian codec; decoding is total.
- **WAL:** segments `wal-{first_commit_ts}.log`, 16-byte header, frames
  `len | crc32c | payload`, one `fsync` per commit. Dense timestamps across segments; an
  invalid frame at the end of the last segment is a torn tail only if no later valid frame
  exists; otherwise corruption.
- **Checkpoint state machine:** under the commit mutex (a P0 deviation from ADR-0002, which
  allows reading through a pin outside the lock; 76 ms at 1M rows, F3): encode the full
  `DurableState` at `visible_ts` → write `….ckpt.tmp`, sync, rename, sync directory → write
  `MANIFEST-{n}` naming the checkpoint with length and CRC, sync, sync directory → delete
  older manifests, checkpoints and covered WAL segments. A crash before the manifest is
  durable leaves the old manifest in force. A checkpoint at an unchanged `visible_ts` is a
  no-op.
- **Recovery state machine:** choose the newest valid manifest → load and verify its
  checkpoint → replay the WAL after `checkpoint_ts`, validating each record → write a
  checkpoint at the recovered `visible_ts` (no-op if unchanged) and create a fresh WAL segment
  → clean up orphans only if a new manifest was written. Representations keep only their
  definitions durable and are rebuilt.
- **Known limitation:** WAL payloads are not masked (deferred to P1 with the user).

## 5. Representations (ADR-0007, ADR-0008, ADR-0009; Phases 3–5, 7b, 7c)

**Shared contract** (`Representation`: `coverage`, `apply`, `prune`): committed data only,
rows by `RowId`, answers only snapshots in `[lower, complete_through]` (otherwise
`NotCovered`), records in dense commit order (`complete_through` is a contiguous prefix).

- **Row store (authoritative):** per table `RowId → version chain` and `key → set of RowIds`;
  applied synchronously in the commit; coverage `[GC horizon, applied_through]`. The
  `DurableState` mirror of latest rows is the checkpoint source.
- **Column projection (derived).** Segment at `T0` (blocks of 1 024 rows; `Int64`
  frame-of-reference bit-packing, `Text` sorted dictionary with bit-packed codes, zone maps)
  plus a typed delta of versions after `T0` (text codes over the segment dictionary).
  Coverage `[max(T0, pruned), complete_through]`. Reads merge by `RowId`: own writes, newest
  delta version in `(T0, T]`, segment.
  - *Lifecycle:* `Registered` → subscribe at `Tb`, build a segment from the row store at
    `Tb` → `CatchingUp` → `Ready`; queue overflow → disconnect → `Registered` (rebuild).
  - *Compaction state machine:* request → pin `T0'`, build a segment from the row store
    without the projection lock → under the lock, if no reset intervened: swap the segment,
    keep delta versions after `T0'`. Coverage below `T0'` is lost; older snapshots fall back to
    the row store (ADR-0007).
  - *Prune:* drop delta versions below the horizon, keep the one visible there.
- **Bitmap index (derived).** `value → Roaring bitmap of RowId.sequence`; bits are added by the
  build and the pump, removed only by the two-step prune (keep-sets under the store lock, then
  filter under the index lock unless anything newer was applied). Superset invariant; dirty
  set D with exactness outside D (ADR-0008 amendment, Phase 7c); bitmaps and D captured
  together under the index read lock.

## 6. Query path (Phase 6, 7b, 7c)

Builder API → binder → rule-based planner (pk equality → row point lookup; indexed equality →
index; projection with every needed column → column scan with zone-map pushdown; else row
scan) → vectorized execution over `Batch` → `ResultSet` of rows. No plan-time coverage check:
forced paths return `NotCovered`; the automatic path falls back to the row store. An exact
index scan drops the conjunct it answered.

---

# Part II — Proposed P1 design

## 7. Goals and non-goals

**Goals (P1):** data larger than memory (paged authority); row-primary and column-primary
tables behind one authority interface; fresh snapshots always covered by cheap
representations; commit tail bounded by a measured invariant; write amplification
proportional to change; persisted representations; columnar query results; WAL format 2.

**Non-goals (P1):** more than one partition per table (so `storage =` is chosen per table,
and key uniqueness stays partition-local); distribution; SQL parser and wire protocol;
serializable isolation; cost-based planning beyond representation choice; approximate
indexes.

## 8. Design

### 8.1 Authority interface

Every table has exactly one **authority**, chosen at `CREATE TABLE`
(`storage = 'row' | 'columnar'`). Every place that names the P0 row store goes through it:
commit validation, representation builds, checkpoint and recovery, and the query fallback.

```rust
/// The authoritative state of one table partition (sketch; async I/O and error types elided).
/// All methods take `&self`: implementations synchronize internally so readers never block
/// the commit (section 8.4).
trait Authority: Send + Sync {
    /// Snapshots it answers: `[lower, applied_through]`. Invariant: `lower <= GC horizon`
    /// (it never drops state a pinned snapshot needs).
    fn coverage(&self) -> SnapshotInterval;

    /// The row holding `key` at snapshot `ts` (uniqueness check when the transaction inserts,
    /// outside the commit section; may do I/O).
    fn key_owner(&self, ts: Timestamp, key: &Value) -> Option<RowId>;
    /// Next `RowId.sequence` (restored on recovery; never reused).
    fn next_sequence(&self) -> u64;

    /// Synchronous apply inside the commit section, in dense commit order; commits and DDL.
    /// Infallible by construction: everything that can fail was checked in validation.
    fn apply(&self, record: &Record);

    // Reads at any snapshot in `coverage()`.
    fn scan(&self, ts: Timestamp, columns: &[ColumnId], filter: Option<&Predicate>) -> BatchStream;
    fn fetch(&self, ts: Timestamp, rows: &[RowId], columns: &[ColumnId]) -> Batch;
    fn get_by_key(&self, ts: Timestamp, key: &Value) -> Option<(RowId, Row)>;

    // Durability: the authority is a manifest component (section 8.6).
    fn durable_state(&self) -> ComponentState;          // what the manifest records for it
    fn checkpoint(&self, ckpt: &mut Checkpointer) -> Result<ComponentState>;
    fn recover(state: &ComponentState, vfs: &dyn Vfs) -> Result<Self> where Self: Sized;
    /// The WAL position replay must start after for this component.
    fn replay_from(&self) -> Timestamp;

    /// GC at `horizon`; incremental (section 8.5).
    fn prune(&self, horizon: Timestamp);
}
```

- The commit protocol keeps its order: validate → WAL `fsync` → apply authority → apply
  synchronous representations → push to asynchronous queues → publish `visible_ts`.
- **Validation never does I/O** (review 2, finding 2). Conflicts only concern changes after a
  pinned `read_ts`, which is at or above the GC horizon, so the engine keeps an in-memory
  **recent-change table**, independent of the authority: `RowId → last commit_ts` and
  `key → last commit_ts` (inserts, updates and deletes alike), written in the commit section
  and pruned at the **conflict horizon** (the oldest read-write transaction's `read_ts`;
  read-only snapshots never commit, so they do not hold it) through the incremental-GC change
  list (section 8.5). Validation checks only this table. Key uniqueness at insert time asks `Authority::key_owner` at the
  transaction's snapshot, outside the commit section; validation then rejects the commit if the
  key changed after `read_ts`. Its size is bounded by the writes since the conflict horizon,
  which the pin policy bounds (section 8.5).
- Representation builds read `Authority::scan` at a pinned snapshot. The query fallback on
  `NotCovered` goes to the authority.
- **Reference implementation** (decision 7): the P0 version map behind this trait, plus a
  configuration switch that runs an engine on references only. Row-primary and column-primary
  authorities are tested against it and against each other with the same histories
  (differential), and each runs the crash loop.

### 8.2 Row-primary store: LSM (decided, question 1)

**Decision (user, 2026-11-02):** the paged row-primary store is an **LSM tree, implemented in
RizzDB** (ADR-0001's reasons for owning recovery still hold). The candidates were a B+tree
with page logging (amends ADR-0002; a second durability model), a B+tree with copy-on-write
pages (high write amplification on random updates, one writer) and an existing LSM library
(recovery we cannot own and simulate).

Why LSM here: the column-primary design (section 8.3) already is an LSM in shape: immutable
segments, a synchronous delta, a manifest and compaction. With an LSM row store, both
authorities share **one durability model** (immutable files named in the manifest, plus
logical WAL replay into the in-memory part), one recovery path and one set of invariants;
ADR-0002's logical WAL stays as it is. Accepted cost: point reads and especially short range
scans are slower than in a B+tree (public benchmarks put short ranges at about 1.5–3×),
writes are as fast or faster; RizzDB's commit tail is dominated by locks and `fsync` today.

- **Memtable** = the row store's synchronous in-memory part, with the same non-blocking design
  as the column delta (section 8.4): an append-only version log and a `RowId` index of sorted
  runs plus an append-only tail.
- **Runs:** immutable sorted files of entries keyed by `(RowId, commit_ts)` with the row image
  or a tombstone; per-run Bloom filter and block index; named in the manifest with the table
  checkpoint timestamp (flush = checkpoint of this component).
- **Versions are entries** (question 2 is therefore moot): a read at `T` takes, per `RowId`,
  the newest entry with `commit_ts <= T` across memtable and runs. Compaction drops versions
  that no snapshot at or above the horizon can see and tombstones below the horizon once no
  older run holds the row.
- **Key index:** a separate LSM of `key → (RowId, commit_ts)` entries, versioned the same
  way, so a reused key (delete then insert) needs no set per key (F7: ~190 B per row).
  Conflict checks use the recent-change table (section 8.1).
- **Compaction** runs in bounded steps under the lock-hold invariant (section 8.5): it writes
  new runs, syncs them and installs them through the checkpointer's manifest switch; readers
  keep the run list they loaded (generations, section 8.4).
- **Mitigations for reads:** Bloom filters (point reads), block cache, a small level 0, and
  prefix Bloom filters for ranges with a fixed key prefix.

### 8.3 Column-primary tables

A column-primary table is a set of **persisted segments** plus a **delta**; there is no row
copy.

- **Writes:** the commit applies mutations to the delta synchronously (section 8.4). An update
  or delete of a segment row is a delta version; at compaction it becomes a **delete bitmap
  entry with its `commit_ts`**.
- **Conflict information survives compaction** because it does not live in segments: the
  recent-change table (section 8.1) keeps every row's and key's last `commit_ts` until the GC
  horizon passes it, whatever compaction does (review 1, finding 1; review 2, finding 2).
- **Lower bound stays at or below the horizon.** The published root holds a **list of
  generations**, each with its lower bound. Compaction at `T0'` adds generation `g+1` and keeps
  `g` (its segment, delta and timestamped delete bitmaps) in the list until the GC horizon
  passes `T0'`; a read at `T` uses the newest generation whose lower bound is at or below `T`,
  so even a scan that starts after the swap can answer an older pinned snapshot (review 1,
  finding 2; review 2, finding 3). There is no fallback below the authority.
- **Key index** (question 7, decided): the row-primary store's LSM key index
  (`key → (RowId, commit_ts)`, section 8.2), shared by both authorities: uniqueness at insert
  time and point reads through `RowId` to a segment position or the delta; its memtable is
  updated synchronously and read without blocking (section 8.4); its runs are manifest
  components.
- **Bounded delta:** compaction is forced when the delta exceeds a size or its oldest version
  exceeds a WAL-volume threshold, so memory and WAL retention stay bounded under sustained
  writes.
- **Durability:** segments and delete bitmaps are files named in the manifest (section 8.6)
  with one **table checkpoint timestamp**: every segment and bitmap reflects all commits up to
  it, and recovery replays the WAL after it into the delta. Compaction is routed through the
  checkpointer (ADR-0012's single writer); it writes new files, syncs them, and they become
  authoritative only through a manifest switch.
- **Point reads and updates** go through the key index to a segment position or the delta; the
  accepted trade-off for tables that are mostly appended and scanned.
- **Scope in P1** (question 3, decided 2026-11-02): P1 ships inserts, updates and deletes for
  column-primary tables, built in two steps: append-only first (interface, persisted segments,
  recovery), then updates and deletes (timestamped delete bitmaps, generations).

### 8.4 Synchronous and asynchronous maintenance

Each representation declares a mode.

- **Synchronous** (column delta, bitmap bits, dirty set): applied in the commit section after
  the authority and before publication. Coverage upper bound = `visible_ts`; no queue, no
  overflow rebuild. Cost measured at the review: ~190 ns per delta row against a 760 µs
  median commit.
- **Asynchronous** (segment builds, compaction, rebuilds, future full-text and vector indexes,
  remote replicas): fed from the change stream with coverage. **One maintenance task per
  asynchronous representation** (F4). Queries on them use a **bounded wait for coverage**,
  then the authority; **bounded staleness** is a later opt-in.

**Failure semantics.** A synchronous representation's apply must not fail: everything that can
(type, size, encoding) is prepared before the WAL write, extending ADR-0003's "prepare" step.
If it panics anyway:

- each synchronous apply runs under `catch_unwind`, so the commit mutex is not poisoned;
- an apply builds its new state privately and publishes it in one step, so a partial apply is
  never visible;
- each representation publishes its own **`applied_through`** with its root or delta length,
  and coverage is checked against that value, never against `visible_ts`;
- a panic sets the representation's lifecycle to disconnected (an atomic that queries check
  after their Acquire load); it is then rebuilt through the handover below;
- the engine is poisoned only when the authority's apply fails.

A test injects a panic in the middle of a record (review 1, finding 7; review 2, finding 1).

**Lifecycle handover** (README invariant 7). A new or rebuilt synchronous representation is
built asynchronously from a pinned snapshot `Tb` and catches up from the change stream. When
its backlog is below a bound, it attaches under the commit section: it applies the remaining
records and from then on receives commits synchronously. It becomes query-visible only after
attaching (review finding 8).

**Non-blocking reads (prerequisite).**

- *Delta* = a **chunked append-only version log** (fixed-size chunks, never reallocated;
  typed column chunks; text codes over the segment dictionary plus an **append-only overflow
  dictionary**) and a **`RowId` index** made of immutable sorted runs plus one **append-only
  unsorted tail** with its own published length (bounded at N entries; readers scan it
  linearly; a full tail is sealed, sorted into a run in the background and swapped in with the
  root). A reader loads the published state once and reads versions with
  `commit_ts <= read_ts`. The writer only appends and publishes with Release ordering
  (review 2, finding 6).
- *Generation swap* (prune and compaction): the maintenance task builds generation `g+1` from a
  pinned view of `g`, re-encoding kept delta versions against the new segment dictionary and a
  new overflow dictionary. It then **catches up iteratively outside the commit section** until
  the remaining tail is below N records, copies that last tail under the section and publishes
  a root that lists both generations (section 8.3). The tail copied under the section is
  therefore bounded by N, not by build time. `g` is released when the horizon passes its upper
  bound and no reader holds it (`Arc` reference counting, question 5, decided). A loom
  model covers the swap against concurrent appends and readers (review 1, finding 4; review 2,
  finding 3).
- *Bitmaps and dirty set:* one **root** published by an atomic pointer swap, holding
  persistent (path-copied) maps from value to Roaring containers and the dirty set. A commit
  builds a new root that shares unchanged containers (it clones only the containers its rows
  touch) and publishes it after the authority. A query captures bitmaps and D with one
  Acquire load of the root, so they are always from the same commit (review finding 6).
- *Prune under synchronous apply:* the P0 two-step prune aborts if anything newer was applied,
  which under synchronous apply is always. The new prune works per row: at time `C` it computes
  keep-sets for a bounded batch of rows changed below the horizon (incremental, section 8.5);
  under the commit section it publishes a new root that applies the filter only to rows whose
  last change is at or before `C` and **skips every row changed after `C`** (their keep-sets
  are stale). Rows filtered and settled leave D. The batch bound keeps the section short; a
  dirty-set size above a threshold triggers a prune. A proptest and a loom model check it, as
  for the P0 prune (review 2, findings 8 and 9).
- *Costs to measure in step 4:* the root rebuild per commit (path copy plus touched
  containers, up to 8 KB each) and the recheck volume, since every written row is dirty until
  the next prune.

### 8.5 Locks and latency (decision 3)

- **Instrumentation first:** hold-time histograms per lock and latch class; a latency run that
  attributes the commit tail.
- **Invariant:** no operation outside the commit section holds a lock or latch the commit waits
  for longer than a bound (question 4, decided): deterministically at most N = 1 024 items per
  hold, checked in CI; p99.9 hold time <= 1 ms and single-row commit p99 <= 5 ms in a latency
  run (manual or nightly, SimVfs, the L1 workload), not in every CI run, because shared
  runners make time limits flaky. It gates the synchronous maintenance step (section 11).
- **Incremental GC:** each authority and representation keeps a list of rows changed since its
  last prune; a prune visits only rows whose changes are at or below the horizon, in bounded
  batches, and carries the rest to the next pass. The same applies to index keep-sets and
  delta pruning (they walk every row today, F3).
- **Checkpoints:** the catalog, `next_sequence` and `next_txn_id` are captured briefly under the
  commit section (they must match `checkpoint_ts`); everything else is read from a pinned
  snapshot outside it, in chunks that release the store lock between them (a single read lock
  over the whole state would still block commit apply for the full encode). The
  `DurableState` mirror is removed.
- **Pin policy** (question 11, decided 2026-11-02): **two horizons and a soft limit for
  reads.**
  - *Conflict horizon* = the oldest read-write transaction's `read_ts`. It bounds the
    recent-change table (memory). Read-write transactions have a **hard age limit** (default
    15 minutes, configurable); an older one fails with `SnapshotTooOld` on its next operation
    or at commit.
  - *Version horizon* = the oldest snapshot of any kind. It bounds old versions (LSM entries),
    retained segment generations and delete bitmaps, and key-owner history. Read-only
    snapshots have a **guaranteed minimum of 24 hours** (configurable); after that they live
    on while the data they retain on disk fits a budget, and only the oldest is revoked
    (`SnapshotTooOld` on its next read) when the budget is exceeded.
  - Memory stays bounded under long reads: in-memory parts a long read-only snapshot would
    hold (delta generations, memtables) are flushed to disk as runs or segments and released;
    the snapshot keeps reading the files.
  - Sizing consequence: with the 24-hour minimum, the disk must hold up to a day of version
    churn on top of the live data in the worst case; metrics expose the oldest snapshot's age
    and the retained bytes.
  - The existing `SnapshotTooOld` error (today only for pinning below the horizon) covers
    revocation too; pins record their creation time (wall clock).
- **Group commit** (open question 8): the WAL `fsync` already happens under the commit mutex,
  and synchronous maintenance lengthens the section further; batching the `fsync` of several
  commits keeps throughput, at the cost of a more complex commit protocol. Decided with the
  step 3 measurements; the Phase 10 measurement was not decision-grade (question 8) and is
  repeated on a real host in the P1 joint review.

### 8.6 Manifest v2, persisted representations and WAL retention

- **Manifest v2** lists **components**: each authority and each persisted representation with
  its files and its own checkpoint timestamp (`replay_from`). One checkpointer (ADR-0012) writes
  it; compaction and representation checkpoints go through it.
- **Recovery v2:** load the newest valid manifest; recover each component from its files;
  replay the WAL from the minimum `replay_from`, applying each record to the components whose
  `replay_from` is below it; then attach synchronous representations and restart asynchronous
  ones.
- **Persisted representations** (decided by the prototype plan, section 1.1: the first P1
  item): projection segments for row-primary tables and index bitmaps are components;
  recovery loads them instead of rebuilding.
- **WAL retention:** a WAL segment can be deleted only when every component's `replay_from` is
  past its last record. An asynchronous representation that falls far behind can drop out of
  retention: before any segment it still needs is deleted, the checkpointer rewrites its
  manifest entry as **`rebuild-required`** (definition only). Recovery v2 rebuilds such
  components and treats a WAL gap for any other component as corruption (review 2, finding 5).
- **WAL format 2:** a random 64-bit **salt per segment**, stored in its header and mixed into
  every frame's CRC (question 6, decided; the SQLite WAL pattern), so a crafted value cannot
  form a valid frame inside a torn tail (the Phase 1 known limitation), and **versioned record
  kinds**, so physical page records (if question 1 picks
  page logging) need no format 3; readers keep accepting format 1 segments.
- **Checkpoint frequency** follows WAL volume (F6).

### 8.7 Columnar query results (decision 1)

`ResultSet` becomes a stream of `Batch`es with column metadata; rows are assembled only at an
API boundary that needs them. The reference evaluator produces the same batches. V3 is re-run
with the Phase 7 method and threshold afterwards.

### 8.8 Schema evolution against segments (question 9, decided)

- **Stable column identity:** `ColumnId` becomes a permanent identifier assigned at
  `CREATE TABLE` / `ADD COLUMN` and never reused; it is no longer the column's position (today
  `TableDef` says "a `ColumnId` indexes this list"). Done in step 1, before any format is
  persisted.
- **Add column** with a default: catalog change only; segments and runs record the schema
  version they were written at, and a column missing there reads as its default.
- **Rename column:** catalog change only (data refers to `ColumnId`).
- **Drop column:** the catalog marks it dropped; queries and new writes no longer see it;
  projections and indexes on it must be dropped first (or the DDL fails); compaction removes
  its data physically.
- **Type changes** are out of P1 (they need segment rewrites and rules for values that do not
  convert).
- All of these are catalog records through the commit section (ADR-0012), visible per
  snapshot like today's DDL.

## 9. Open questions (for the user)

1. ~~**Paged row-primary store and its durability model.**~~ **Decided 2026-11-02: LSM, own
   implementation** (section 8.2).
2. ~~**Version storage.**~~ **Moot with LSM:** versions are `(RowId, commit_ts)` entries (section 8.2).
3. ~~**Column-primary scope in P1.**~~ **Decided 2026-11-02: inserts, updates and deletes,
   in two steps** (append-only first, then updates and deletes; section 8.3).
4. ~~**Lock-hold bound.**~~ **Decided 2026-11-02: a work limit in CI and a time target in a
   latency run.** CI checks deterministically that every lock hold outside the commit section
   processes at most N = 1 024 items (GC rows, compaction blocks, prune rows). A latency run
   (manual or nightly, SimVfs, the L1 workload) checks p99.9 hold time <= 1 ms per lock and
   single-row commit p99 <= 5 ms. Values revisited after step 3 (section 8.5).
5. ~~**Reclamation for non-blocking structures.**~~ **Decided 2026-11-02: `Arc` generations
   published through a lock held only for the swap or clone** (no `unsafe`, which the workspace
   forbids; no new dependency; loom-modelable through the `sync` shim). `arc-swap` is the
   upgrade if measurements show contention on the root (section 8.4).
6. ~~**WAL masking scheme.**~~ **Decided 2026-11-02: a random 64-bit salt per segment, stored
   in the segment header and mixed into every frame's CRC** (the SQLite WAL pattern): a frame
   is valid only with its segment's salt, so a crafted value cannot form one. No payload
   transform. Closes the Phase 1 known limitation (section 8.6).
7. ~~**Column-primary key index.**~~ **Decided 2026-11-02: the same LSM key index as the
   row-primary store** (`key → (RowId, commit_ts)` runs in the manifest, versioned, not
   limited by memory; section 8.3).
8. ~~**Group commit.**~~ **Decided 2026-11-02: decide after the step 3 measurements** on a
   real disk (commit-section time with `fsync` and the new synchronous work, several writers);
   if needed, group commit comes before step 4. The commit pipeline is designed now with
   separate phases (validate and assign timestamp, write and confirm, publish) so it can be
   added without a rewrite.
   **Phase 10 measurement (2026-11-03, [results](../experiments/phase-10-results.md)):** on the
   agent's VM (overlay root on a write-back virtio disk) `sync_data` p50 117 µs, fsync share
   of the commit section 92 %, about 7 100 commits/s saturated at every writer count, paced
   1 000 commits/s with `commit()` p99 5.28 ms. The numeric validity gate passed, but the
   device is the overlay/VM/write-cache class the gate is meant to exclude, so **nothing is
   decided and group commit stays off**; the measurement is repeated on the user's host in the
   P1 joint review (the rule would say "adopt" on these figures; the outcome rests only on
   the device-validity argument). The same runs show writer starvation on the unfair commit
   mutex under saturation (single calls up to 4.3 s at 16 writers, with or without
   checkpoints), which an ordered group-commit queue removes: input to the host decision.
   The commit pipeline is split into `prepare`, `validate_and_assign`, `write` and `publish`
   (Phase 10 item 9).
9. ~~**Schema evolution scope.**~~ **Decided 2026-11-02: add, rename and drop column, all
   metadata-only; type changes later.** `ColumnId` becomes a stable identifier instead of a
   position before anything is persisted (section 8.8).
10. ~~**Storage I/O.**~~ **Decided 2026-11-02: buffered I/O with a small block cache.** The
    `Vfs` interface gains `read_at`, `sync_data` and directory sync; a `std::fs` adapter; the
    cache holds decoded blocks (indexes, Bloom filters, hot blocks) and the OS caches raw data.
    `SimVfs` stays the deterministic crash model, plus process-kill tests on a real file
    system. Direct I/O only after measurements; `mmap` is out (I/O errors as crashes, needs
    `unsafe`).
11. ~~**Pin policy.**~~ **Decided 2026-11-02: two horizons.** Read-write transactions: hard
    age limit, default 15 minutes (bounds the in-memory conflict data). Read-only snapshots:
    guaranteed 24 hours, then kept while retained data fits a disk budget; only the oldest is
    revoked under pressure (section 8.5).

All open questions of this RFC are decided.

## 10. Alternatives considered

- **Keep everything in memory and only shrink it:** addresses F7, not data larger than memory
  or F6 (review decision 4).
- **Asynchronous maintenance with a gap overlay:** every query would merge recent commits in
  every representation (review decision 2).
- **Column-primary in a later phase** behind a generic interface (the agent's recommendation):
  lower risk; the user chose it as a P1 goal, so section 11 orders the work to validate the
  interface early.
- **Concurrent data structures throughout** (lock-free version maps): a large rewrite of
  structures the paged store replaces anyway.

## 11. Proposed P1 order (input to the P1 plan)

1. **Authority interface and reference implementation**, stable `ColumnId`s. The P0 store behind it, plus a
   minimal **in-memory, append-only column-primary authority** to validate the interface
   early; differential tests through it. Lock-hold instrumentation.
2. **WAL format 2** (masking): independent and cheap.
3. **Lock-hold invariant in CI** and the parts that carry over to the paged store: the
   change list for incremental GC and prunes, chunked reads that release locks, the
   recent-change table, one maintenance task per asynchronous representation (F3, F4); group
   commit decided from these measurements. Gate for step 4.
4. **Synchronous maintenance** on non-blocking delta, bitmaps and dirty set, with the
   lifecycle handover and loom models; F5 closed.
5. **Columnar query results**; V3 re-run.
6. **Manifest v2 and recovery v2**, then the **LSM row-primary store** (memtable, runs,
   compaction, key index), whose runs the manifest names; checkpoints from snapshots.
7. **Persisted representations and WAL retention** (`rebuild-required`).
8. **Column-primary tables** (scope per question 3): persisted segments, timestamped delete
   bitmaps, key index, crash-safe compaction; differential against row-primary.
9. **Measurements:** V1–V4 again, commit p99 under the invariant, write amplification,
   recovery time with persisted representations, column-primary load and scan.

Each step ends with the full definition of done and an agent code review; steps 2, 6, 7 and 8
also with crash-loop runs.

## 12. Review log

| Source | Finding | Resolution |
| --- | --- | --- |
| agent review 1 | 1 (high) column-primary conflict checks wrong after compaction | Per-row `commit_ts` column in segments, delta timestamps, key side map until the horizon (8.3) |
| agent review 1 | 2 (high) authority lower bound above the horizon after compaction | Invariant `lower <= horizon` in the trait; compaction keeps version information until the horizon passes `T0'` (8.1, 8.3) |
| agent review 1 | 3 (high) background page flushing vs logical WAL | Structure and durability model made one open question with three options (8.2, Q1) |
| agent review 1 | 4 (high) appends lost during a delta generation swap | Swap protocol: tail copied under the commit section; loom model (8.4) |
| agent review 1 | 5 (high) delta `RowId` index and dictionary not specified | Chunked log, sorted-run `RowId` index, overflow dictionary (8.4) |
| agent review 1 | 6 (high) bitmap/dirty-set capture, path copying, prune starvation | One root with bitmaps and D, one Acquire load; per-row prune (8.4) |
| agent review 1 | 7 failures during synchronous apply poison the engine | Prepare before WAL; disconnect only the representation; poison only for the authority (8.4) |
| agent review 1 | 8 lifecycle of synchronous representations | Handover: async catch-up, attach under the commit section (8.4) |
| agent review 1 | 9 trait shape (`&mut`, coverage, DDL, live key, high-water mark, checkpoint shape, partition scope) | Trait revised; per-table storage, one partition in P1 (8.1, 7) |
| agent review 1 | 10 column-primary delta unbounded, replay start, manifest writer | Forced compaction, table checkpoint timestamp, manifest v2 through the checkpointer (8.3, 8.6) |
| agent review 1 | 11 column-primary key index unspecified | Specified in outline; structure as open question 7 |
| agent review 1 | 12 incremental GC carry-over, prunes, checkpoint lock claim | Carry-over and incremental prunes; brief capture under the commit section stated (8.5) |
| agent review 1 | 13 Q7 not open, scope, missing questions, order | Persisted representations decided by the plan; scope proposal; questions on page logging, key index, group commit added; order revised (minimal columnar authority in step 1, masking early, invariant gates sync maintenance); F4 addressed (8.4) |
| agent review 1 | 14 Part I: publication order, checkpoint under the commit mutex, `DurableState` order, no-op recovery checkpoint | Corrected (3, 4) |
| agent review 1 | 15 Part I: build sets bits, projection lower bound, missing state machines | Corrected; commit, checkpoint, recovery, projection lifecycle and compaction state machines added (3–5) |
| agent review 2 | 1 (high) a disconnected synchronous representation still claims coverage; poisoned mutex | Per-representation `applied_through`, atomic lifecycle, `catch_unwind`, private build and one-step publish, panic-injection test (8.4) |
| agent review 2 | 2 (high) conflict checks would do I/O under the commit mutex; insert-then-delete missed | In-memory recent-change table of rows and keys (deletes included), pruned at the horizon; uniqueness via `key_owner` outside the section (8.1, 8.3) |
| agent review 2 | 3 (high) old generations unreachable for new reads; unbounded tail copy | Root lists generations with lower bounds; iterative catch-up, tail ≤ N under the section; re-encoding (8.3, 8.4) |
| agent review 2 | 4 bounds fail under a long-lived pin | Pin policy section and open question 11 (8.5, 9) |
| agent review 2 | 5 dropped component read as corruption | `rebuild-required` manifest entry before deletion (8.6) |
| agent review 2 | 6 mutable `RowId` run unspecified | Append-only unsorted tail with a published length, sealed and sorted in the background (8.4) |
| agent review 2 | 7 order: manifest after the paged store; step 3 builds replaced parts | Manifest v2 with the paged store; step 3 limited to parts that carry over (11) |
| agent review 2 | 8 bitmap root cost unmeasured; dirty-set growth | Measured in step 4; size-triggered prune (8.4) |
| agent review 2 | 9 per-row prune rule imprecise | Rule stated (skip rows changed after `C`), batch bound, proptest and loom (8.4) |
| agent review 2 | 10 page logging would need WAL format 3 | Versioned record kinds in format 2 (8.6) |
| agent review 2 | 11 missing questions; group commit tied to step 3 | Pin policy added; conflict data decided (recent-change table); group commit decided with step 3 (9) |

