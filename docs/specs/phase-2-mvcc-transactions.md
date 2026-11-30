# Phase 2 — MVCC transactions (M2)

- **Status:** Implemented (2026-11-01; approved 2026-11-01, by agent judgment; decisions delegated by the user)
- **Plan section:** [`docs/prototype-plan.md` → Phase 2](../prototype-plan.md#phase-2--m2-mvcc-transactions-2-weeks)
- **ADRs accepted with this spec:** 0003 (single commit sequencer, publication, commit stream —
  the commit stream part is implemented in Phase 4), 0006 (snapshot registry and GC horizon).
  Already accepted and implemented here: 0004, 0005 (Phase 0), 0002, 0012 (Phase 1).
- **Rules relied on from ADRs accepted in later phases:**
  - ADR 0011: real OS threads are allowed only in `loom` tests and non-deterministic stress
    tests. The `Executor` trait is implemented when the first background task appears
    (Phase 4, Q4).

## Goal and exit criteria

Phase 2 builds the transactional engine: concurrent transactions over an in-memory
multi-version row store, the serialized commit section on top of the Phase 1 durable layer,
snapshot pins and version GC. Its semantics are exactly the Phase 0 model's.

Exit criteria:

1. **Differential equality (deterministic).** For at least 10 000 seeded Phase 0 histories
   (extended with GC operations), the engine produces exactly the model's `OpResult`s,
   including `RowId`s, snapshots, errors and commit timestamps.
2. **Concurrent correctness.** A multi-threaded stress test (at least 200 seeded runs, 4–8
   threads) records every transaction's snapshot, reads, write results, commit decision point
   and outcome; replaying that record through the model reproduces every result.
3. **Atomic publication.** Concurrent readers never observe part of a transaction (checked by
   criterion 2 and by a dedicated multi-row invariant test).
4. **Safe reclamation.** GC interleaved with transactions never changes a result a pinned
   snapshot can observe; with no pins, GC leaves at most one version per live row and removes
   rows whose latest version is a tombstone.
5. **Durability carried over.** After a simulated crash, the engine recovers to the model state
   at some `k` in `[last_acknowledged, last_written]` (engine-level variant of the Phase 1
   harness, at least 300 seeds); a commit after `CommitOutcomeUnknown` returns `Poisoned` while
   reads keep working.
6. `loom` tests of the snapshot registry and publication protocol pass.

## Scope

**In scope:** crate `rizzdb-txn` with `Engine`, `Txn`, the version store with a key index, the
commit section, `SnapshotRegistry`, `SnapshotPin`, historical reads, GC; integration with
`rizzdb_log::Durable`; Phase 0 history executor made generic so it drives both model and engine;
`Op::Gc`; `insert_as` on the model for the stress-test replay; the tests above.

**Out of scope:** the commit stream and its consumers (Phase 4); the `RowRepresentation` trait
and ordered range scans (Phase 3); background or automatic GC and checkpointing (explicit
calls only); group commit; pin expiry; serializable isolation.

**Plan changes:**
- The primary-key index moves from Phase 3 to this phase (Q2), because SI key conflicts
  (ADR 0005) and `get_by_pk` need it. Phase 3 keeps the `RowRepresentation` trait and ordered
  range scans.
- The `Executor` trait is deferred to Phase 4 (Q4). In Phase 2 a generated history *is* the
  deterministic schedule, at operation granularity: run single-threaded, no operation blocks,
  because every lock is uncontended, so no mapping of blocking onto an executor is needed yet.
  The real-thread stress test is the non-deterministic test ADR 0011 allows.

## References studied

- `refs/toydb/src/storage/mvcc.rs`: version visibility and SI conflicts over a KV store.
  RizzDB differs by assigning `commit_ts` at commit under one lock (ADR 0003), so it needs no
  active-transaction set: a version is visible iff `commit_ts <= read_ts`.
- `refs/postgres/src/backend/storage/ipc/procarray.c` (`ComputeXidHorizons`): the horizon is
  computed under the same lock that registers snapshots, which is ADR 0006's rule.
- `refs/duckdb/src/transaction/duck_transaction_manager.cpp` (`CleanupTransactions`,
  durability bounds): cleanup of old versions only below the lowest active start time, and
  snapshots never exposing non-durable commits.

## Design

### Crate layout

```text
crates/rizzdb-txn/src/
├── lib.rs        # Engine, EngineConfig, re-exports
├── sync.rs       # std / loom shim for the registry and publication atomics
├── registry.rs   # SnapshotRegistry, SnapshotPin
├── store.rs      # VersionStore: version chains, key index, GC
├── catalog.rs    # catalog history and snapshot-scoped lookup
└── txn.rs        # Txn: write set, overlaid reads, writes, commit
```

Dependencies: `rizzdb-core`, `rizzdb-log`; dev: `rizzdb-model`, `proptest`, `rand`,
`rand_chacha`, `loom` (behind `cfg(loom)`).

### Errors (added)

```rust
SnapshotTooOld { requested: Timestamp, horizon: Timestamp },   // pin_at below the horizon
```

### Engine state

```rust
pub struct Engine {
    commit: Mutex<CommitSection>,          // the single commit section (ADR 0003)
    poisoned: AtomicBool,                  // set by the commit section; checked by every write path
    visible_ts: AtomicU64,                 // published prefix; Release on store, Acquire on load
    store: RwLock<VersionStore>,           // version chains, key index, catalog history, sequences
    registry: Arc<SnapshotRegistry>,
    next_txn_id: AtomicU64,
}

pub struct EngineConfig { pub durable: DurableConfig }

struct CommitSection {
    durable: Durable,                      // WAL, DurableState, checkpoints (Phase 1)
    poisoned: bool,
}
```

`DurableState` is kept as the durable mirror of the latest committed state (Q1): it validates
records and is the source of checkpoints, while the version store serves MVCC reads. The
memory cost (latest rows held twice) is accepted for P0.

### Version store

```rust
struct VersionStore {
    catalog: CatalogHistory,
    tables: BTreeMap<TableId, TableVersions>,
}
struct TableVersions {
    next_sequence: AtomicU64,                      // next RowId sequence (fetch_add under a read lock)
    rows: BTreeMap<RowId, Vec<Version>>,           // strictly ascending commit_ts
    keys: BTreeMap<Value, BTreeSet<RowId>>,        // every row that ever held the key and is not yet reclaimed
}
struct Version { commit_ts: Timestamp, row: Option<Row> }   // None = tombstone
```

- **Visible version** of a row at `T`: the newest version with `commit_ts <= T`; the row is
  absent if there is none or it is a tombstone.
- A row's key never changes, so `keys` maps a key to all rows that held it at some time. The
  row visible at `T` for key `k` is the unique row in `keys[k]` whose visible version at `T` is
  live (`get_by_pk`).
- **Apply** (commit step 4) appends one version per mutation with the commit's timestamp and
  inserts new rows into `keys`.

### Locks

There are three locks: the `commit` mutex, the `store` RwLock and the registry mutex.

- **Order:** `commit` → `store`. The registry mutex is a leaf: it is never held while another
  lock is taken, and no other lock is held while it is taken (pinning happens before any store
  access).
- Each public `Txn` or `Engine` operation takes the `store` lock **at most once**; internal
  helpers take `&VersionStore` and never lock again (std's RwLock blocks new readers while a
  writer waits, so a recursive read could deadlock against a waiting commit).
- Store lock poisoning (a panic while a writer held it) is ignored with
  `unwrap_or_else(PoisonError::into_inner)`: a panic can only happen in an apply whose versions
  have `commit_ts > visible_ts`, which is never published, so readers cannot see them.

### Catalog history

The engine keeps the catalog as an append-only list of `(commit_ts, CatalogVersion, TableDef)`,
like the model, inside the version store. `Snapshot.catalog_version` is the version current at
`read_ts`; every table lookup goes through the snapshot's catalog (`UnknownTable` /
`UnknownTableName` otherwise).

`create_table`, under the commit lock:
1. If poisoned: `Poisoned`. `TableDef::validate` → `InvalidSchema`; a name already in the latest
   catalog → `TableExists`. Neither consumes a timestamp (the model's order: validate first).
2. `TableId` = number of tables; `commit_ts = visible_ts + 1`; build the `CatalogRecord` and call
   `durable.commit`.
3. Under the store write lock: append the catalog entry and add the table's `TableVersions`
   (sequence 0).
4. Publish `visible_ts`.

Recovery maps catalog version `i + 1` to table `i`; that holds while `create_table` is the only
DDL and must be revisited when index DDL arrives (Phase 4–5).

### Snapshot registry (ADR 0006)

```rust
pub struct SnapshotRegistry { inner: Mutex<BTreeMap<Timestamp, usize>> }   // pin counts
pub struct SnapshotPin { ts: Timestamp, registry: Arc<..> }                // RAII, Drop unpins

impl SnapshotRegistry {
    fn pin_current(&self, visible: &AtomicU64) -> SnapshotPin;   // load visible_ts and pin, under the lock
    fn pin_at(&self, ts: Timestamp, visible: &AtomicU64) -> Result<SnapshotPin>; // ts >= horizon, ts <= visible
    fn horizon(&self, visible: &AtomicU64) -> Timestamp;         // min(pins) or visible_ts, under the lock
}
```

- All three operations take the registry lock; `visible_ts` is loaded inside it.
- **Publication order.** The commit section applies versions to the store, **then** stores
  `visible_ts` (Release). A reader pins `read_ts = visible_ts` (Acquire) and only reads
  versions with `commit_ts <= read_ts`, all of which were applied before the store. Versions
  of later commits that a concurrent apply is adding have `commit_ts > read_ts` and are
  invisible, so a reader never sees part of a transaction.
- Because `visible_ts` only grows and new pins are taken under the lock at or above the
  current value, the horizon is monotonic (the `loom` test checks this).

### Transactions

```rust
impl Engine {
    pub fn create(vfs: Arc<dyn Vfs>, config: EngineConfig) -> Result<Engine>;
    pub fn open(vfs: Arc<dyn Vfs>, config: EngineConfig) -> Result<Engine>;
    pub fn create_table(&self, def: TableDefInput) -> Result<(TableId, Timestamp)>;
    pub fn begin(&self) -> Txn<'_>;                                // pins current snapshot, allocates TxnId
    pub fn read_at(&self, ts: Timestamp) -> Result<ReadTxn<'_>>;   // historical read via pin_at
    pub fn visible_ts(&self) -> Timestamp;
    pub fn gc(&self) -> GcStats;
    pub fn checkpoint(&self) -> Result<()>;
}

impl Txn<'_> {   // the same methods and semantics as ModelTxn (Phase 0 spec, "Semantics")
    pub fn snapshot(&self) -> Snapshot;
    pub fn table(&self, name: &str) -> Result<TableId>;
    pub fn insert(&mut self, t: TableId, row: Row) -> Result<RowId>;
    pub fn update(&mut self, t: TableId, id: RowId, row: Row) -> Result<()>;
    pub fn delete(&mut self, t: TableId, id: RowId) -> Result<()>;
    pub fn get(&self, t: TableId, id: RowId) -> Result<Option<Row>>;
    pub fn get_by_pk(&self, t: TableId, key: &Value) -> Result<Option<(RowId, Row)>>;
    pub fn scan(&self, t: TableId) -> Result<Vec<(RowId, Row)>>;
    pub fn commit(self) -> Result<Option<Timestamp>>;
    pub fn abort(self);
}
```

`ReadTxn` offers the read methods only. A `Txn` holds its `SnapshotPin` until commit, abort or
drop. Dropping an uncommitted `Txn` aborts it.

- **Write set and reads:** exactly the Phase 0 model's net-effect map, transition table,
  overlaid `scan`, and `get`/`get_by_pk` defined through the overlay. Failed writes have no
  effect; writes never return `WriteConflict`.
- **RowId allocation:** at insert time, `fetch_add` on the table's sequence counter, outside the
  commit section (ADR 0004), **after** the table lookup, `check_row` and the `DuplicateKey`
  check passed (the model's error order; otherwise differential `RowId`s diverge). Recovered
  from `DurableState.next_sequence`.
- **TxnId:** allocated at `begin` from `next_txn_id`, recovered from `DurableState`.

### Commit section (ADR 0003)

`Txn::commit`:

1. Empty net write set → release the pin, return `Ok(None)`. No lock taken, no timestamp.
2. Lock `commit` (a std-poisoned mutex counts as poisoned). If poisoned: `Poisoned`.
3. **Validate** under a read lock of the store, exactly as the model's steps 2–3: row conflicts
   in `(TableId, RowId)` order, then key conflicts in `(TableId, key)` order, using
   `keys[k]` to find every row that held the key.
4. Build the `CommitRecord` (`commit_ts = durable.state().visible_ts + 1`, asserted equal to the
   engine's `visible_ts + 1`; the txn's `TxnId`; the catalog version current at `commit_ts`;
   mutations sorted, full after-images) and call `durable.commit(record)`.
   - `CommitOutcomeUnknown`: set `poisoned`, return it.
   - `TransactionTooLarge`: return it as is; not poisoned, no timestamp consumed, nothing applied.
   - `InvalidRecord`: an engine bug (validation in step 3 makes it impossible); panic.
5. **Apply** to the store under its write lock.
6. **Publish:** `visible_ts.store(commit_ts, Release)`.
7. Unlock, release the pin, return `Ok(Some(commit_ts))`.

A panic between steps 4 and 6 std-poisons the commit mutex, which counts as poisoned. Reads,
`begin`, `read_at` and `gc` keep working when poisoned; `Engine::checkpoint` checks the engine's
poisoned state itself and returns `Poisoned`.

For the stress test, `commit` can report its **decision point**: the `visible_ts` it validated
against (`decided_at`). This is test instrumentation exposed as
`Txn::commit_traced(self) -> (Result<Option<Timestamp>>, Option<Timestamp>)`; `decided_at` is
`None` for read-only commits and for `Poisoned` (no validation happened).

### Garbage collection (ADR 0006)

`Engine::gc()`:

1. `H = registry.horizon(&visible_ts)`.
2. Under the store's write lock, for every row: keep the version visible at `H` (unless it is a
   tombstone) and every version with `commit_ts > H`; drop the rest. A row with no kept
   version is removed from `rows` and from `keys`; a key with no rows left is removed.
3. Return `GcStats { versions_removed, rows_removed, horizon: H }`.

GC never touches `DurableState` or the WAL. Because readers hold pins at or above `H` and read
only versions visible at their `read_ts >= H`, GC never removes anything a reader can see.

### Recovery

`Engine::open` calls `Durable::open`, then builds the version store from `DurableState`: one
version per live row with its original `commit_ts`, keys indexed, catalog history rebuilt from
the table definitions and their `created_at` (catalog versions in creation order),
`visible_ts = state.visible_ts`, sequences and `next_txn_id` from the high-water marks. No
history before `visible_ts` exists (ADR 0006).

### Changes to the Phase 0 model crate

- `HistoryTarget` trait with `begin`, the `Txn` operations, `commit`, `abort` and `create_table`,
  implemented for the model; `history::execute` becomes generic over it. The engine
  implements it in its tests. Behavior and `OpResult`s are unchanged for the model.
- `Op::Gc` (no-op for the model, `Engine::gc` for the engine), generated with probability
  `gc_ratio` at each step (default 0; the differential test uses 0.05). With 0 no random number
  is drawn, so existing seeds generate the same histories. `HistoryTarget` includes `gc`, and
  `Op::txn()` returns `Option<u32>` (`None` for `Gc`).
- `ModelTxn::insert_as(m, t, id, row)`: like `insert` with a caller-given `RowId` (unused,
  `next_sequence` set to `max(next_sequence, id.sequence + 1)`), for the stress-test replay.

## Test plan

| Exit criterion | Tests |
| --- | --- |
| 1 | **Differential.** 10 000 seeded histories (`gc_ratio` 0.05) run on the model and on an engine over `SimVfs`; every `OpResult` must be equal. A test that `gc_ratio = 0` reproduces the Phase 0 histories exactly. |
| 2, 3 | **Stress.** 200 seeds, each with 4–8 transaction threads plus one thread calling `gc()` and `read_at` in a loop and an occasional `checkpoint()` (real threads, file-level `#[allow(clippy::disallowed_methods)]` citing ADR 0011) running random transactions on a small key space against one engine; each records `read_ts`, every op with its result (assigned `RowId`s included), `decided_at`, outcome and `commit_ts`. Verification builds one sequential model history: successful commits ordered by `commit_ts`; each failed commit right after the commit at its `decided_at`; each `Begin` right after the commit at its `read_ts`; each transaction's other ops between its `Begin` and its commit, in their original order; inserts replayed with `insert_as` and the engine's `RowId`. At one position the order is: all `Begin`s, then those transactions' other ops, then failed or read-only commits and aborts, then the next successful commit. The model must reproduce every recorded result. Engine-reported facts are checked too: successful `commit_ts` values are dense and equal `decided_at + 1`; each thread's next `begin` has `read_ts` at least its own last `commit_ts`. **Multi-row invariant test:** writers move value between two rows keeping their sum constant; concurrent readers' scans must always see the constant sum. |
| 4 | Included in criterion 1 (GC ops interleaved with open transactions). Unit tests: after GC with no pins, each live row has exactly one version and tombstoned rows are gone (also from `keys`); `read_at(ts)` below the horizon is `SnapshotTooOld`; a pinned `read_at` keeps returning the same scan across GCs and later commits. |
| 5 | **Engine crash harness:** 300 seeds of the Phase 1 harness pattern driving the engine (histories via `HistoryTarget`, random halt, crash, `Engine::open`), checking `k` bounds and model equality via `versions_at`. **Poisoning:** `fail_syncs` on one commit → `CommitOutcomeUnknown`, later commits `Poisoned`, `begin`/reads/`gc` still work. |
| 6 | `loom` (`RUSTFLAGS="--cfg loom" cargo test -p rizzdb-txn --release loom`): (a) a pinner and a publisher: the pinned `read_ts` is never below a horizon GC already used; (b) two pinners and GC: horizon monotonic; (c) apply-then-publish on the engine's own `apply_and_publish` and `VersionStore` code (using the shimmed `RwLock` and `AtomicU64`): a reader that pinned `T` never observes a version with `commit_ts > T`. Run in CI as a separate step. **Unit tests:** `create_table` rules (mirroring the model's), `TransactionTooLarge` not poisoning. |

## Open questions

None. Resolved on 2026-11-01 by agent judgment (decisions delegated by the user):

1. **Durable mirror:** keep `DurableState` as the durable latest-state mirror and checkpoint
   source; latest rows are held twice in memory, accepted for P0.
2. **Primary-key index:** in Phase 2; Phase 3 keeps the trait and ordered range scans.
3. **`loom` scope:** the registry and the engine's own apply-and-publish code through a `sync`
   shim.
4. **`Executor` trait:** deferred to Phase 4 (see Plan changes).

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-2/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | `HistoryTarget`, `Op::Gc`, `insert_as` in the model crate | Phase 0 tests unchanged and green; `gc_ratio = 0` reproduces existing histories | — | Implemented, agent-reviewed | 90b0d78 |
| 2 | `rizzdb-txn` crate: `sync` shim, `SnapshotRegistry`, `loom` tests | Registry unit tests; loom tests (a)–(c) | — | Implemented, agent-reviewed | 32beab9 |
| 3 | Version store, catalog history, `Txn` reads/writes, commit section on `Durable`, recovery | Unit tests per commit step; poisoning | 1, 2 | Implemented, agent-reviewed | d5b39bb |
| 4 | GC and historical reads | GC unit tests; `SnapshotTooOld` | 3 | Implemented, agent-reviewed | 3ae0427 |
| 5 | Differential test and engine crash harness | Exit criteria 1, 4, 5 | 3, 4 | Implemented, agent-reviewed | 6425c23 |
| 6 | Stress test and multi-row invariant test | Exit criteria 2, 3 | 3 | Implemented, agent-reviewed | 7a92823 |

## Implementation notes

- **`TableDefInput`** moved from the model crate to `rizzdb-core`, so the engine does not depend on
  test infrastructure.
- **Commit mutex** is a plain `std::sync::Mutex` outside the loom shim; loom models the registry,
  `visible_ts` and the version store's `RwLock`.
- **loom test (c)** was mutation-checked: swapping apply and publish makes it fail.
- **Stress test interleaving** (2026-11-01): over 200 seeds, 12 780 transactions had a commit land
  between their snapshot and their decision point, and 7 107 ended in a write conflict; the test
  asserts at least 1 000 and 100. It runs in about 1.3 s.
- **Panics under the store write lock** can come from an apply or from GC. A GC panic mid-pass
  leaves stale key-index entries or empty chains, which are harmless (no reader result depends on
  them), so ignoring lock poisoning stays safe. The mutex-poison path has no test: after fixing the
  oversized-DDL panic there is no cheap way to trigger a panic inside the commit section.
- **Timings (debug build):** differential 10 000 histories about 19 s; engine crash harness
  300 seeds under 1 s.

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| spec | agent round 1 | 1 lock order and recursive read locks unspecified (DDL vs reader deadlock) | Catalog and sequences moved into the store; three locks with a fixed order; one store lock per operation |
| spec | agent round 1 | 2 `create_table` error handling unspecified | Steps spelled out (validate, `TableExists` before any timestamp); unit test |
| spec | agent round 1 | 3 panic poisoning breaks reads; checkpoint not poisoned | Store lock poisoning ignored (unpublished versions); mutex poisoning counts as poisoned; engine checks before checkpoint |
| spec | agent round 1 | 4 no concurrent GC, `read_at` or checkpoint in the stress test | GC/`read_at` thread and occasional checkpoints added |
| spec | agent round 1 | 5 Executor deferral not recorded against ADR 0011 and the plan | Plan change note |
| spec | agent round 1 | 6 replay trusts engine-reported `read_ts` and `decided_at` | Density, `decided_at + 1`, per-thread monotonic `read_ts` checks |
| spec | agent round 1 | 7 tie-break order in the sequential history | Order stated |
| spec | agent round 1 | 8 `TransactionTooLarge` path; `commit_ts` source | Stated; assertion against `Durable` |
| spec | agent round 1 | 9 `gc_ratio` default contradicts implementation | Default 0; differential uses 0.05 |
| spec | agent round 1 | 10 loom (c) would test a re-implementation | Runs on the engine's own code via the shim |
| spec | agent round 1 | 11 small ambiguities (`EngineConfig`, `decided_at` for read-only, `Arc` registry, allocation order, catalog mapping) | All stated |
| spec | agent round 1 | 12 over-engineering (extra locks, harness size) | Locks reduced; crash harness 300 seeds |

The changes were moderate (no redesign of the protocol), so no second agent round was run.
| 1–6 | agent code review | 1 oversized `create_table` panicked and poisoned the engine | `TransactionTooLarge` returned unchanged; unit test |
| 1–6 | agent code review | 2 nothing committed after recovery (catalog version, `next_txn_id` mutants survived) | Commit after recovery in the crash harness and a unit test with fresh `TxnId`s; `debug_assert` on the recovered catalog version |
| 1–6 | agent code review | 3 no commit from a snapshot older than DDL | Unit test |
| 1–6 | agent code review | 4 GC key-index cleanup unobservable | `key_index_len` and assertion |
| 1–6 | agent code review | 5 recovered version timestamps and recorded `TxnId`s unchecked | Crash harness compares `latest_versions` with `versions_at`; `TxnId` test above |
| 1–6 | agent code review | 6 stress `read_at` results discarded | Recorded and compared with the model after replay |
| 1–6 | agent code review | 7 vacuous "no commit after unknown" assertion | Every later commit must fail as poisoned |
| 1–6 | agent code review | 8 validation silent on a reclaimed row | `debug_assert` that rewritten rows exist |
| 1–6 | agent code review | 9 `create_table` took the store lock twice | One read guard |
| 1–6 | agent code review | 10 GC panic under the write lock not mentioned; mutex-poison path untested | Recorded below; no cheap trigger exists once finding 1 is fixed |

## Retro

- One spec round was enough for a moderate change; the rule "second round only for redesigns" saved time without missing issues in code review.
- Mutation-checking loom tests (swap apply and publish, see it fail) is cheap and proves the model tests something; it became standard in Phases 4 and 5.
- Untestable paths (mutex poisoning after the panic fix) should be argued in the spec instead of chasing an artificial trigger.
