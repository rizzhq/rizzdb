# Phase 8 — Authority interface, reference authority and lock instrumentation

- **Status:** Implemented (2026-11-02; approved 2026-11-02, agent judgment; P1 delegated by the user 2026-11-02)
- **Plan section:** [P1 plan](../p1-plan.md), Phase 8
- **ADRs:** 0013 (accepted with this spec), 0020 (identity part), 0017 (recent-change table,
  single horizon until Phase 10), 0019 (instrumentation only)

## Goal and exit criteria

Put every authoritative read and write behind the `Authority` trait (ADR-0013), keep the P0
version map as the reference authority, validate the trait with a second, columnar
implementation, move commit validation off the row store, and measure lock holds.

1. The engine names no authority type outside its construction: commit apply, reads,
   representation builds, GC and the query fallback go through `Authority`.
2. All P0 tests pass unchanged in what they assert.
3. A test-only in-memory **append-only columnar authority** passes the model differential
   suite on insert-only histories, the same suite the reference authority passes.
4. Commit validation uses the **recent-change table**; a property test shows it decides every
   conflict exactly like the P0 checks (`changed_after`, `key_changed_after`) on random
   histories.
5. `Engine::lock_stats()` reports, per lock, a hold-time histogram, the maximum hold and the
   maximum work per hold; the L1 latency run prints them.

## Scope

**In:** the trait (Phase 8 shape), a `Catalog` split from the per-table data, the reference
authority, the recent-change table with the single P0 horizon, the columnar test authority
selected by configuration, `ColumnId` semantics (ADR-0020), lock instrumentation.

**Out:** durability through the trait (Phase 13: today's `DurableState` checkpoint and
recovery stay), two horizons and the pin policy (Phase 10), synchronous representations
(Phase 11), a persisted `storage` option (Phase 9/15: format change), the work bound itself
(Phase 10).

## Design

### Stable column ids (ADR-0020)

ADR-0020 makes `ColumnId` an index into an **append-only slot list**: `TableDef.columns` never
removes or reorders a slot; Phase 16's `DROP COLUMN` marks a slot dropped and later rows hold
`Null` there. Today's row layout and codecs already satisfy this; Phase 8 only documents it on
`TableDef` and `ColumnId` and adds a test that no code path reorders or removes slots.

### Catalog and tables

`VersionStore` splits into:

```rust
pub(crate) struct Catalog {            // the P0 catalog history, unchanged
    tables: Vec<CatalogEntry>, projections: Vec<ProjectionEntry>, indexes: Vec<IndexEntry>,
}
pub(crate) struct Store {              // behind the existing store RwLock (now a catalog lock)
    pub catalog: Catalog,
    pub tables: BTreeMap<TableId, Arc<dyn Authority>>,
}
```

Readers take the store lock only to resolve the catalog and clone the table's
`Arc<dyn Authority>`; authority methods synchronize internally (ADR-0013: `&self`). The store
lock is no longer held across row work.

- **Lock order:** commit mutex → store lock → authority lock. An authority lock is never held
  together with a projection or index lock (today's store rule, unchanged).
- **Every commit reaches every authority** (ADR-0013): commit apply calls `apply` on every
  table's authority, with an empty slice for untouched tables, inside one store read hold, then
  publishes. So every authority's `applied_through` equals the last published commit, and
  `check_covered`, keep-sets and coverage behave as in P0.
- **Creation:** `create_table` inserts the catalog entry and the new authority in one store
  write hold, before publication; `from_durable` constructs authorities the same way, choosing
  the columnar test authority by the same configuration.
- **Atomic multi-table visibility:** readers see a commit only after `visible_ts` is published,
  which happens after every authority applied it, so a reader never sees one table's part of a
  commit without another's.

### The trait (Phase 8 shape)

```rust
pub trait Authority: Send + Sync {
    /// `[lower, applied_through]`; `lower` never above the GC horizon.
    fn coverage(&self) -> SnapshotInterval;
    /// Allocates the next `RowId.sequence` (never reused).
    fn allocate_sequence(&self) -> u64;
    /// Whether the authority applies updates and deletes (the columnar test authority does
    /// not); `Txn::update` and `Txn::delete` fail with `Error::Unsupported` at operation time.
    fn supports_updates(&self) -> bool;
    /// Applies one table's mutations of a commit (possibly none), in commit order; advances
    /// `applied_through` to `commit_ts`. Infallible.
    fn apply(&self, commit_ts: Timestamp, mutations: &[&RowMutation]);
    /// Reads at a covered snapshot.
    fn get(&self, ts: Timestamp, id: RowId) -> Option<Row>;
    fn get_by_key(&self, ts: Timestamp, key: &Value) -> Option<(RowId, Row)>;
    fn scan(&self, ts: Timestamp) -> Vec<(RowId, Row)>;                    // RowId order
    fn scan_key_range(&self, ts: Timestamp, range: &KeyRange) -> Vec<(RowId, Row)>; // key order
    /// GC at `horizon`.
    fn prune(&self, horizon: Timestamp) -> GcStats;
    // Transitional (replaced in the phase named):
    /// Retained versions per row at `horizon`, with the `applied_through` they reflect,
    /// captured under one lock hold (index keep-sets; Phase 11 per-row prune).
    fn retained_at(&self, horizon: Timestamp) -> (Timestamp, Vec<(RowId, Vec<(Timestamp, Option<Row>)>)>);
    /// One version per live row at recovery, then `finish_recovery` (Phase 13 component
    /// recovery replaces both).
    fn restore(&self, id: RowId, commit_ts: Timestamp, row: Row);
    /// Sets coverage to `[visible_ts, visible_ts]` after recovery.
    fn finish_recovery(&self, visible_ts: Timestamp);
    /// Tests and measurements.
    fn latest(&self) -> Vec<(RowId, Timestamp, Row)>;
    fn version_count(&self) -> usize;
    fn key_count(&self) -> usize;
}
```

Returning rows by value is cheap (`Row` is an `Arc`); streaming (`BatchStream`) arrives with
Phase 12's columnar results. Authorities are constructed with `(def, created_at,
next_sequence)`.

### Reference authority

`RefAuthority` = the P0 `TableVersions` (version chains, key map, `next_sequence`) behind one
`RwLock` per table, with the P0 algorithms moved unchanged (`committed_at`, `visible`,
`scan_key_range`, `gc`, `retained_at`, `restore_row`). `supports_updates` is true. It is the
production authority until Phase 13 and the reference afterwards.

### Recent-change table (ADR-0017, single horizon)

```rust
pub(crate) struct ConflictTable {
    rows: HashMap<(TableId, RowId), Timestamp>,     // last commit_ts per row
    keys: HashMap<(TableId, Value), Timestamp>,     // last commit_ts per primary key
    by_ts: VecDeque<(Timestamp, Vec<Entry>)>,       // for pruning in commit order
}
```

- Owned by the commit section (inside the commit mutex), so it needs no lock of its own.
- **Write:** at commit apply, for each mutation: the row's entry, and the key's entry: for a
  put the new row's key; for a delete the key of the row deleted, which the transaction
  recorded when it read the row (`WriteOp::Delete` gains the key).
- **Validate:** an update or delete of row `r` conflicts if `rows[r] > read_ts`; an insert of
  key `k` conflicts if `keys[k] > read_ts`. A missing entry means "no change after the
  horizon", and every live transaction's `read_ts` is at or above the horizon (it is pinned),
  so no conflict is missed.
- **Prune:** GC publishes its horizon in an atomic; each commit, inside the section, pops at
  most `max(1 024, 2 × its writes)` items at or below it (ADR-0019; at least as many as it
  records, review finding 1), removing a `rows`/`keys` entry only if it still holds that same
  timestamp (a newer write must not be dropped). GC never takes the commit mutex.
- **Recovery:** starts empty; after recovery no transaction is older than the recovered
  `visible_ts`.
- Equivalence with P0: P0's `key_changed_after` is "any row that ever held `k` has a version
  after `read_ts`". A row that held `k` changes only by a put (with key `k`: updates keep the
  key, `PrimaryKeyChanged` forbids otherwise) or a delete (recorded with `k`), so the table
  records exactly those events. An insert followed by a delete in one transaction collapses to
  no write and records nothing, as in P0.
- **Debug cross-check:** `RefAuthority` keeps P0's `changed_after` and `key_changed_after`; in
  debug builds commit validation runs both and asserts the same verdict and the same
  `ConflictTarget` (row conflicts before key conflicts, first in write-set order).

### Columnar test authority

`AppendOnlyColumnar` (in `rizzdb-txn`, test support, selected by
`EngineConfig::columnar_tables: Vec<String>`, documented as test-only and not persisted:
recovery must use the same configuration):

- typed column chunks (`rizzdb_core::Column` per table column, `Dict` for text over an
  append-only dictionary), a `RowId` vector and a `commit_ts` vector, one `RwLock`;
- a key map `key → RowId`;
- `supports_updates` is false: `Txn::update` and `Txn::delete` on such a table fail with the
  new `Error::Unsupported { message }` at operation time, so nothing reaches the commit;
- sequences are allocated at insert but committed in any order, so a `BTreeMap<RowId, slot>`
  gives `scan` its `RowId` order; reads at `ts` take rows with `commit_ts <= ts`, rebuilding
  `Row`s from the columns;
- `prune` does nothing (no old versions); `retained_at` returns each row's single version.

### Lock instrumentation (ADR-0019, measurement only)

- `rizzdb_txn::locks`: a `LockClass` enum (`Commit`, `Store`, `Authority`, `Projection`,
  `Index`, `Registry`, `Subscription`) and `LockStats` per class: count, total, max, and a log2
  histogram of hold times in microseconds, plus the maximum work per hold. `Projection` and
  `Index` time the per-representation state locks only; the projection and index **map**
  locks (`projection_states`, `index_states`, ...) are not ADR-0019 subjects and stay untimed.
- Stats are per engine: `EngineInner` owns a `LockStats` table (one cache-padded set of relaxed
  atomic counters per class), and the engine takes its locks through timed helpers
  (`self.locks.read(&self.store, LockClass::Store)` etc.) that record the **wait** time and the
  **hold** time on drop; the commit mutex goes through the same helper.
- Code that does batch work under a lock reports its item count on the guard
  (`guard.work(n)`): GC rows, keep-set rows; checkpoint rows are returned by
  `rizzdb-log`'s checkpoint and reported on the commit guard.
- `EngineConfig::lock_stats` switches recording on; the L1 run is measured both ways and the
  overhead must stay below 3 % of commits/s, else the default is off outside benches (review
  finding 2: it is off; the bench turns it on).
- Under `--cfg loom` the helpers record nothing.
- `Engine::lock_stats() -> Vec<(LockClass, LockStatsSnapshot)>`; the bench's latency run prints
  them.

## Test plan

- Existing suites unchanged (exit criterion 2).
- Differential: the model history suite runs with `columnar_tables = ["items"]` on insert-only
  histories (`HistoryConfig::insert_only`, no extra random draws when false), and with the
  reference authority on the same histories (exit criterion 3).
- Conflict-table equivalence: random histories, every commit validated both ways (P0 checks
  kept in the test, the table in the engine) (exit criterion 4).
- `Error::Unsupported` for update and delete on the columnar test authority; nothing reaches
  the WAL.
- Lock stats: unit tests for the histogram; the latency run prints them (exit criterion 5).
- Loom: the two `store.rs` models and the `index.rs` prune model ported to the new structure,
  plus a model of a two-table commit against a reader (atomic visibility).
- Columnar authority: update and delete fail with `Unsupported`; `visible_ts`, WAL length and
  the poison flag are unchanged afterwards.
- Conflict table: a high-contention generator (small key space, stale `read_ts`, GC between
  begin and commit, delete and reinsert of a key in one transaction, key reuse after another
  transaction's delete, reopen mid-history) with the debug cross-check on.
- `ColumnId` slots: a debug assertion on every catalog append that the new definition's
  columns extend the previous one's.

## Open questions

None. Decided by agent judgment (P1 delegated by the user, 2026-11-02):

1. The recent-change table lands in Phase 8 (with the single horizon), because the columnar
   authority cannot answer `changed_after` cheaply and validation must leave the row store
   before a second authority exists.
2. The columnar authority's selection is a test-only configuration, not a persisted table
   option, until a format change (Phase 9) can carry it.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-8/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1a | Catalog split, `Authority` trait, `RefAuthority`, construction, coverage, every-commit apply, `ColumnId` assertion | Exit criterion 2 | — | Reviewed | b4743c1, 977e13c |
| 1b | Reads, builds, GC, fallback and keep-sets through the trait; loom ports | Exit criteria 1, 2 | 1a | Reviewed | 5c80374 |
| 2 | Recent-change table, `WriteOp::Delete` with key, debug cross-check, contention test | Exit criterion 4 | 1b | Reviewed | c2048c2, 977e13c |
| 3 | Append-only columnar test authority, `Error::Unsupported`, insert-only differential | Exit criterion 3 | 2 | Reviewed | e24e189 |
| 4 | Lock instrumentation, per-engine stats, latency-run output, overhead check | Exit criterion 5 | 1b | Reviewed | ccda442, 977e13c |

## Implementation notes

Item 1a:

- The trait is public (`rizzdb_txn::Authority`, module `authority`); `RefAuthority`
  (`reference.rs`) is crate-private, and `EngineInner::new_authority` is the only code that
  names an authority type.
- Two transitional trait methods beyond the Phase 8 shape: `changed_after` and
  `key_changed_after` returning `Option<bool>` (default `None`). They carry P0's checks for the
  debug cross-check (item 2) without downcasting `Arc<dyn Authority>`; until item 2 they are
  the validation itself.
- DDL commits reach every authority too: `apply_ddl_and_publish` applies `apply(ts, &[])` to
  every authority and changes the catalog in one store write hold, so `applied_through` equals
  the last published commit of any kind (P0's `add_*` advanced it the same way). Data commits
  apply under one store read hold (`apply_and_publish`).
- `Representation` is no longer implemented by the row store (the struct is gone);
  `Engine::coverage` reports `Authority::coverage`. The trait stays for derived
  representations.
- The `ColumnId` slot assertion (`store::columns_extend`) requires each old slot to keep its
  type and nullability (names may change: `RENAME COLUMN` is allowed by ADR-0020) and the same
  primary key.
- Builds, keep-sets and GC already call the trait in 1a (mechanically, to keep the crate
  compiling); transaction reads still hold the store lock around authority calls until 1b.
- The P0 debug assertion "row reclaimed under a pin" in validation needed the version chains;
  it returns with item 2 as an `Authority::get` check.

Item 1b:

- Transaction reads resolve the table under one store read hold (`Txn::resolve`: catalog
  check, catalog-only work such as `check_row` and range validation, `Arc` clone) and call the
  authority after releasing it. Index queries and the row-store references of projection and
  index queries resolve the catalog first and clone the authority in a second short hold (P0's
  index queries also took the store lock twice).
- `Txn::update` keeps P0's error order (`RowNotFound` before row-check errors before
  `PrimaryKeyChanged`): the row check runs under the catalog hold, its result is reported after
  the visibility check.
- Index scans recheck and fetch rows with one `Authority::get` per row (no batch fetch in the
  Phase 8 trait).
- Loom: the two `store.rs` models read through the released-store pattern; the new
  `loom_two_table_commit_is_atomic_for_readers` checks atomic multi-table visibility. All three
  fail when `visible_ts` is published before the apply (checked once by hand).

Item 2:

- `conflict::PRUNE_BATCH` (1 024) counts recorded items (one row or one key entry, ADR-0019's
  "item"), not whole commits: a commit's entries may be popped across several calls. Each data
  commit prunes at the start of its section, before validation; DDL does not prune.
- GC raises `EngineInner::conflict_horizon` (a std `AtomicU64`, `fetch_max`); the table grows
  only between GCs, like the version chains.
- The key of every write is computed once under the store read hold (for puts from the
  catalog definition, for deletes from `WriteOp::Delete(key)`) and used for validation and for
  recording. Recording happens after the durable append succeeded, before apply.
- The debug cross-check (`Txn::cross_check`) also restores P0's "reclaimed under a pin"
  assertion through `Authority::get`; it is skipped for a write set touching an authority that
  answers `None` (the columnar test authority). A deliberately broken prune (dropping newer key
  entries) makes the contention test fail in the cross-check (checked once by hand).
- The contention test (`tests/conflicts.rs`) runs the engine and the model side by side and
  compares every result. After a reopen the engine allocates sequences from the durable state,
  while the model also skipped the sequences of aborted inserts, so the test matches rows by
  the insert that created them (a model → engine `RowId` map).

Item 3:

- `AppendOnlyColumnar` (`columnar.rs`) is compiled into the library (it must be selectable
  from integration tests); `EngineConfig::columnar_tables` documents it as test-only. Text
  columns are `Dict` columns over an empty shared dictionary, so every string lands in the
  append-only `extra` list.
- `prune` reclaims nothing but raises the coverage lower bound to the horizon, so coverage
  behaves exactly like the reference authority's (`lower` stays at or below the horizon).
- `apply` panics on a `Delete` (an engine bug: `Txn::delete` already failed with
  `Unsupported`); a duplicate `RowId` or key is a debug assertion.
- `Txn::update` and `Txn::delete` check `supports_updates` right after resolving the table
  (before visibility), so they fail with `Unsupported` even for the transaction's own insert.
- `HistoryConfig::insert_only` turns the update and delete draws (30..70) into inserts; with
  `false` the generator is unchanged (tested).
- Differential: 3 000 insert-only histories (GC, ranges, projection, index) run on the
  columnar and the reference authority against the model; the query crate adds 1 000
  insert-only query histories on the columnar authority (every forced path and the automatic
  fallback against the reference evaluator).

Item 4:

- Authorities, the snapshot registry and subscriptions record their own lock holds, so they
  receive the engine's `Arc<LockStats>`: the authority constructors take it as a fourth
  argument (`(def, created_at, next_sequence, locks)`), the registry and subscriptions get
  `with_locks` constructors (`SnapshotRegistry::new` stays, recording nothing).
- Counters: per class, 8 cache-padded counter sets (one per thread stripe, assigned
  round-robin) instead of one, summed by `lock_stats()`, so threads do not share counter
  lines. The count is the histogram's sum. Helpers try the lock first and time a wait only when
  that fails; the guard releases the lock before writing the counters; maxima are written only
  when exceeded. Histogram bucket 0 is < 1 µs, bucket `i` is `[2^(i-1), 2^i)` µs.
- Work reported per hold: authority scans (rows), GC (`prune`, rows walked), keep-sets
  (`retained_at`, rows), index prune (keep-set rows), subscription `take` (records), and
  checkpoint rows on the commit guard through the new `Durable::checkpoint_rows`
  (`Durable::checkpoint` is unchanged).
- The store hold of a data commit covers the authority applies, including their wait for an
  authority write lock (the spec's "inside one store read hold"), so the store's maximum hold
  equals the longest authority stall.
- Bench: `rizzdb-experiment latency [--lock-stats 0|1]`; `Latencies::locks` holds, per class,
  holds during the run, hold p50 / p99 / p99.9 (bucket upper bounds, capped at the maximum)
  and maximum, mean hold, mean and maximum wait, maximum work per hold, and the histogram.

L1 latency run (`rizzdb-experiment latency --seconds 60`, 1 M rows, 1 000 commits/s paced,
2026-11-02, lock statistics on):

| Lock | Holds | Hold p50 / p99 / p99.9 / max | Mean hold | Wait mean / max | Max work |
| --- | --- | --- | --- | --- | --- |
| Commit | 59 870 | 16 µs / 512 µs / 64.2 ms / 64.2 ms | 205 µs | 170 µs / 79.8 ms | 1 005 034 (checkpoint) |
| Store | 2 622 797 | 1 µs / 2 µs / 16 µs / 58.4 ms | 4.3 µs | 0 / 0 | 0 |
| Authority | 2 151 795 | 1 µs / 4 µs / 8 µs / 62.2 ms | 7.6 µs | 19 µs / 71.5 ms | 1 006 062 (keep-set, GC) |
| Projection | 235 600 | 1 µs / 12.2 ms / 12.2 ms / 12.2 ms | 202 µs | 287 µs / 12.3 ms | 0 |
| Index | 361 365 | 1 µs / 32 µs / 256 µs / 315 ms | 1.2 µs | 0.4 µs / 315 ms | 1 006 038 (prune) |
| Registry | 1 576 671 | 1 µs / 1 µs / 2 µs / 44 µs | 95 ns | 26 ns / 88 µs | 0 |
| Subscription | 154 398 | 1 µs / 2 µs / 4 µs / 159 µs | 154 ns | 0 / 46 µs | 268 |

The 1 024-items-per-hold bound (ADR-0019, Phase 10) is far from met: keep-sets, GC and the
checkpoint each walk about 1 M rows under one hold; the Phase 10 work bound addresses that.

Overhead (same run, lock statistics off vs on): 997.13 vs 997.46 commits/s (the run is paced
at 1 000/s, so the < 3 % criterion holds with no measurable difference); write p99 57.1 vs
57.4 ms; point read p50 1.58 vs 1.79 µs (five timed locks per read). A saturated variant
(`--commit-rate 1000000`, 30–60 s, eight alternating pairs) commits 41–52 k/s with statistics
on vs 48–61 k/s off (about 12–16 % fewer). A microbenchmark of the helpers (4 threads on one
`RwLock`) shows 427 vs 421 ns per contended acquisition, so the direct cost does not explain
it; skipping only the projection and index classes recovered most of it. Saturated throughput
is dominated by the GC keep-set and prune holds on the authority every 100 ms and varies by
±10 % between identical runs; the difference is recorded for review, not resolved.

Review (agent code review of items 1a–4, `Work-Item: phase-8/review`):

- Conflict-table prune budget: each data commit prunes up to
  `conflict::prune_budget(batch, writes) = max(batch, 2 × writes)` items, at least what it can
  record, so a bulk load (> 512 writes per commit) no longer outgrows the horizon. The budget
  uses the write-set size before validation (an aborted commit prunes as if it would record).
  Keys are stored per table (`HashMap<TableId, HashMap<Value, Timestamp>>`) and looked up by
  reference; `record` takes the keys by value (one clone, for the map).
  `EngineConfig::conflict_prune_batch` (`#[doc(hidden)]`, default 1 024) lets tests lower the
  minimum, and
  `Engine::conflict_table_len` (`#[doc(hidden)]`) reports the table size. Decided by agent
  judgment (delegated 2026-11-02): the per-commit budget counts the writes rather than the
  items actually recorded (equal for a successful commit), so the prune can run before
  validation as before.
- Lock helpers read the clock outside every hold: the time taken before `try_acquire` is the
  acquisition time of an uncontended acquisition, and the guard is released before the hold
  time is read. A commit-mutex acquisition that finds the mutex poisoned records nothing.
- The projection and index map locks (`projection_states`, `projection_state`,
  `index_states`, `index_state`, and the DDL inserts) are untimed; `Projection` and `Index`
  now time only the per-representation state locks.
- DDL (`apply_ddl_and_publish`) advances every authority under a store **read** hold (the
  commit mutex excludes data commits, so this is the data-commit protocol), then changes the
  catalog and inserts a new table's authority under a short store write hold, then publishes.
  Readers resolve the catalog at their snapshot, and the new entries carry the DDL's
  `commit_ts`, so nothing is visible before `visible_ts` is published, as before. This
  replaces item 1a's "one store write hold". New loom model
  `loom_ddl_is_atomic_for_readers` (a reader resolves the new table iff it observed the DDL,
  and every authority it reaches covers its snapshot); it fails when publication precedes the
  authority apply (checked once by hand).
- `tests/conflicts.rs` gains a two-table variant with a prune budget of 3 items (prunes stop
  inside a commit's entries; later commits write the same rows and keys), cross-checked
  against the model, and a bulk-load test (20 commits of 2 000 inserts with GC after each keep
  the table at or below 4 000 rows and 4 000 keys; the old budget reaches 20 000). Both
  new conflict tests and the unit test `bulk_load_stays_bounded` fail with the old fixed
  budget or an unconditional key removal (checked once by hand).

Overhead re-measured after the fixes (`rizzdb-experiment latency --commit-rate 1000000
--seconds 10`, 1 M rows, ten alternating on/off pairs, 2026-11-02, another agent building on
the same 10-core machine):

| Lock statistics | Commits/s mean (min–max) | Point read p50 mean |
| --- | --- | --- |
| on | 62 159 (51 212–68 726) | 2.05 µs |
| off | 68 558 (58 891–73 878) | 1.93 µs |

The mean gap is 9.3 % (per-pair differences −0.4 % to −25.9 %, median −8.1 %), above the 3 %
criterion, so `EngineConfig::lock_stats` now defaults to **off**; the bench's engines
(`background_engine_with`, `rizzdb-experiment latency --lock-stats 1` by default) turn it on
explicitly. Decided by agent judgment (delegated 2026-11-02): the cause of the remaining gap
(the timed authority and store holds on the read path, counter cache traffic) is left for
Phase 10, where the work bound changes the hold profile.

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review 1 | B1 (high) per-table apply leaves untouched authorities behind | Every commit applies to every authority; `retained_at` returns its `applied` |
| spec | agent review 1 | B2 (high) conflict-table prune could drop newer entries; GC vs commit mutex | Equality check; horizon in an atomic, popped by commits in bounded steps |
| spec | agent review 1 | B3 recovery construction | Constructor `(def, created_at, next_sequence)` and `finish_recovery` |
| spec | agent review 1 | B4 equivalence test unreachable, underspecified | Debug cross-check in validation; high-contention generator |
| spec | agent review 1 | B5 `check` cannot tell insert from update; order; scan order | `supports_updates`, `Unsupported` at operation time; `RowId` map; side-effect asserts |
| spec | agent review 1 | B6 instrumentation misses the commit mutex, global stats, overhead | Per-engine helpers incl. commit mutex; wait and hold; switch and < 3 % overhead check |
| spec | agent review 1 | B7 lock order, creation atomicity, loom ports | Stated; ports and a two-table model listed |
| spec | agent review 1 | B8 item 1 too big; untestable `ColumnId` test | Split into 1a/1b; debug assertion on catalog append |
| 1–4 | agent code review | 1 conflict table drains at a fixed rate; bulk loads grow it without bound; key clone per lookup (`txn.rs:1075`, `conflict.rs:65-106`) | Budget `max(1 024, 2 × writes)`; per-table key maps looked up by reference; bulk-load tests |
| 4 | agent code review | 2 lock-stats overhead: clock reads inside holds, map locks timed, overhead unresolved (`locks.rs:259-266`, `363-366`) | No clock read inside holds; map locks untimed; re-measured 9.3 % gap, `lock_stats` default off outside benches |
| 1a | agent code review | 3 DDL holds the store write lock while waiting for every authority write lock (`store.rs:274-277`) | Authorities applied under a store read hold, write hold only for the catalog change; loom model |
| 4 | agent code review | 4 phantom hold recorded on the poisoned commit-mutex path (`locks.rs:316-324`) | Stats dropped in that arm |
| 2 | agent code review | 5 no test of a prune resuming inside a commit's entries, nor of two tables | Two-table variant of `tests/conflicts.rs` with a test-settable prune batch of 3 |
| spec | agent code review | 6 map-lock timing undocumented; Reference authority says "`check` accepts everything" | Spec states map locks are untimed; `supports_updates` is true |

## Retro

- Running the P0 checks next to the recent-change table in debug builds (the cross-check) made
  the switch cheap to trust: a deliberately broken prune failed both conflict suites at once.
  Keeping the old implementation as an oracle is worth repeating when Phase 13 replaces the
  reference authority.
- The fixed prune budget was correct but not bounded under bulk loads; a budget proportional
  to the commit's own work is the pattern for every Phase 10 maintenance step.
- The < 3 % instrumentation criterion was tied to a paced run that cannot detect throughput
  loss. Overhead criteria need a saturated measurement with alternating pairs; the remaining
  ~9 % gap moves to Phase 10, with `lock_stats` off by default meanwhile.
- One implementation agent committed another agent's worktree by `git add -A`; agents now stage
  paths explicitly and `.claude/worktrees/` is ignored.
