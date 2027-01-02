# MVCC, Concurrency Control, and Transactions

## At a Glance

RizzDB implements **Snapshot Isolation with First-Committer-Wins (FCW)**. Readers capture an
immutable `(read_ts, catalog_version)` snapshot and never block writers; writers accumulate private
changes in a unified `WriteOverlay` (spilling to disk if large), serialize contended rows through an
in-memory `RowLockTable`, and commit through a single **four-stage `CommitPipeline`** that assigns
dense monotonic timestamps and batches WAL fsyncs via group commit.

Schema changes (`CREATE`/`ALTER`/`DROP`/`TRUNCATE`) run inside the **same transactional engine** via
a private `StagedCatalog` overlay — so multi-statement DDL + DML transactions roll back cleanly,
support savepoints, and publish atomically.

```mermaid
flowchart LR
    p1["1. Prepare\n(no locks)\nValidate, pre-sync .blb,\nprepare .seg deltas"] --> p2["2. Sequence\n(CommitSection)\nPrune ConflictTable,\nFCW check, WAL append,\nassign commit_ts"]
    p2 --> p3["3. Durability\n(outside CommitSection)\nSync leader fsyncs WAL,\nraises durable_ts"]
    p3 --> p4["4. Publish\n(flat combining)\nApplySink::apply,\n.seg deltas,\nraise visible_ts"]
```

### Core Invariants

1. **Strict watermark order:** `visible_ts <= assigned_ts` and `durable_ts <= assigned_ts`; commits
   publish in strict `commit_ts` order, and `Durability::Sync` commits never become visible before
   `durable_ts >= commit_ts`.
2. **Two GC horizons (`version <= conflict`):** `conflict` (oldest active `ReadWrite` pin) bounds
   `ConflictTable` pruning; `version` (oldest pin of any kind) governs MVCC row and tombstone
   reclamation.
3. **Lock-hold bound & total rank order:** Outside `CommitSection`, no lock that `CommitSection`
   waits for may hold more than `WORK_BOUND = 1_024` items, and every production lock follows a
   static typed rank hierarchy enforced in debug/`loom`/`shuttle` and `xtask`.
4. **FCW is the correctness authority:** `RowLockTable` serializes contended writers in memory to
   prevent wasted work, while `ConflictTable` + `CommitValidator` remain the final authority for
   isolation and DDL–DML safety.
5. **Isolated staged DDL IDs:** Uncommitted DDL uses disjoint `bit 31` (`STAGED_ID_BIT`) IDs and
   never enters global `ConflictTable`, `RowLockTable`, or `EngineInner::table` (enforced via
   `CommittedTableId`).

### Code Map

| Crate / File | Responsibility | Key Entry Points |
| --- | --- | --- |
| `rizzdb-sync` | Typed ranked locks, `Clock`, `loom`/`shuttle` seams | [`crates/rizzdb-sync/src/locks.rs`](../../crates/rizzdb-sync/src/locks.rs) (`RankedMutex`, `KeyedRankedMutex`) |
| `rizzdb-txn` (commit) | Single commit sequencer, group commit, DDL–DML validation | [`crates/rizzdb-txn/src/commit_fence.rs`](../../crates/rizzdb-txn/src/commit_fence.rs), [`crates/rizzdb-txn/src/txn/commit_validator.rs`](../../crates/rizzdb-txn/src/txn/commit_validator.rs) |
| `rizzdb-txn` (state) | Snapshot pins, row locks, unified spilled write overlay | [`crates/rizzdb-txn/src/registry.rs`](../../crates/rizzdb-txn/src/registry.rs), [`crates/rizzdb-txn/src/lock_table.rs`](../../crates/rizzdb-txn/src/lock_table.rs), [`crates/rizzdb-txn/src/txn/overlay.rs`](../../crates/rizzdb-txn/src/txn/overlay.rs) |
| `rizzdb-log` (catalog) | Additive catalog WAL codec (`CATALOG_KIND_VERSION_1..16`) | [`crates/rizzdb-log/src/codec/mod.rs`](../../crates/rizzdb-log/src/codec/mod.rs) |

*Related specs:* [storage-and-wal.md](storage-and-wal.md) ·
[indexes-and-segments.md](indexes-and-segments.md) · [memory-and-io.md](memory-and-io.md)

---

## 1. Timestamps, Identifiers, and MVCC Data Model

All identity and time values are distinct newtypes in `rizzdb-core` (raw integers never cross crate
boundaries as bare parameters). Authoritative tables store `(RowId, commit_ts) -> Option<Row>`
(`None` = tombstone); reads at snapshot `T` pick the newest entry with `commit_ts <= T`, overlaid
with private uncommitted writes.

| Type | Width / Domain | Allocation & Reuse Invariant |
| --- | --- | --- |
| `Timestamp(u64)` | `0` = initial; first commit `1` | Monotonic, dense, assigned solely by the commit sequencer ([ADR-0003](../adr/0003-single-commit-sequencer.md)) |
| `TxnId(u64)` | Monotonic `u64` | Never used as commit order; never reused across durable records (including orphan `KIND_TXN_CHUNK`/`KIND_TXN_ABORT`); freshly allocated on row-lock retry |
| `TableId(u32)`, `IndexId(u32)` | Committed `0..0x7FFF_FFFF`; staged `STAGED_ID_BIT \| offset` | Dense sequential committed IDs; staged DDL uses disjoint `bit 31` (`0x8000_0000..=0xFFFE_FFFF`, excluding `SELF_TABLE_SENTINEL = u32::MAX`) and remaps to `base_count + offset` on commit under FCW |
| `ColumnId(u16)` | Monotonic append-only per table | Stable across `ADD`/`DROP`/`RENAME COLUMN` so existing `.run` files are never rewritten ([ADR-0020](../adr/0020-stable-column-ids-and-schema-evolution.md)) |
| `RowId { sequence: u64 }` | 8 B table-local monotonic `u64` | Allocated at insert time; once durable, never reused even after delete and GC |
| `CatalogVersion(u64)` | Incremented per DDL commit | Uniquely determined by `read_ts` because DDL consumes a `commit_ts` |
| `Snapshot` | `{ read_ts, catalog_version }` | Captured atomically together when pinned in `SnapshotRegistry` |

- **High-water marks:** `next_sequence` is persisted per table in the manifest and `next_txn_id` in
  `.sys`. Recovery restores each to `max(manifest, max_replayed_wal + 1, max_live + 1)` so GC'd rows
  and orphan chunks never cause ID reuse.

---

## 2. Commit Sequencer, Group Commit, and Watermarks

A single commit sequencer (`CommitPipeline`,
[`crates/rizzdb-txn/src/commit_fence.rs`](../../crates/rizzdb-txn/src/commit_fence.rs)) enforces
dense commit timestamps and ordered cross-table publication
([ADR-0003](../adr/0003-single-commit-sequencer.md),
[ADR-0023](../adr/0023-group-commit-and-watermarks.md)). All durable commit, DDL, and direct
manifest-install paths enter through `CommitFence` (`enter_txn`, `enter_ddl`, `durable_commit`,
`durable_commit_pair`, `enter_exclusive_manifest`), centralizing `CloseState`, `poisoned`,
`bulk_gate`, WAL sync, and `CommitOutcomeUnknown` handling.

| Watermark | Meaning | Updated By |
| --- | --- | --- |
| `assigned_ts` | Highest `commit_ts` appended to WAL (`next = assigned_ts + 1`) | `CommitSection` only |
| `durable_ts` | Monotonic WAL fsync point | Group-commit sync leader (`fetch_max`) |
| `visible_ts` | Monotonic publication point where new snapshots pin | Flat-combining publish stage (`Release`) |

<details>
<summary>Four-stage pipeline mechanics, draining & poison semantics</summary>

1. **Prepare (outside locks):** Validate writes, enforce slowdown/stall admission, pre-sync `.blb`
   files ([ADR-0089](../adr/0089-out-of-row-blob-storage-for-large-values.md)), and prepare
   derived-index signed deltas
   ([ADR-0083](../adr/0083-derived-indexes-are-manifest-registered-segments.md)).
2. **Sequence (inside `CommitSection`, `rank::COMMIT = 5`):** Check `!closed`/`!poisoned`; prune
   `ConflictTable` at `conflict_horizon`; check pin age (`SnapshotTooOld`); validate FCW conflicts
   and schema; encode & size-check record (`TransactionTooLarge` returns cleanly before state
   mutation); assign `commit_ts = assigned_ts + 1` and append unsynced to WAL; record conflicts;
   advance `assigned_ts`; push to publish queue; update leaf `SyncPoint`.
3. **Durability (outside `CommitSection`):** `Durability::Sync` waits until
   `durable_ts >= commit_ts`. First waiter becomes **leader** under `LockClass::Durability`
   (`rank::LEAF`), releases it, runs serialized `sync_data` (one sync mutex prevents a later
   `fdatasync` from hiding a kernel error), raises `durable_ts` (`fetch_max`), and wakes waiters.
   `Durability::Async` skips waiting for its own fsync (still ordered behind earlier unsynced `Sync`
   commits); `Engine::sync()` syncs to `assigned_ts`.
4. **Publish via flat combining (inside `CommitSection`):** Drain publish-queue heads in `commit_ts`
   order while `Async` or (`Sync` and `commit_ts <= durable_ts`): infallible `ApplySink::apply` on
   touched tables only, bounded signed deltas on derived `.seg` indexes, bounded commit-stream
   broadcast (slow subscribers disconnect rather than blocking commits), and
   `visible_ts.store(commit_ts, Release)`.

- **Drain & failure invariants:** Non-commit holders (DDL, checkpoint capture, freezes, installs,
  subscriptions) acquire the *draining* section, syncing to `assigned_ts` directly (no leader wait
  cycle) and publishing the whole queue so `durable_ts == assigned_ts == visible_ts`; nothing
  persisted may cover `> durable_ts`. Any WAL append/sync error or unwind after sequencing poisons
  the engine read-only (cleared only by restart), wakes all waiters, and returns
  `Error::CommitOutcomeUnknown` (never `Poisoned`) to sequenced committers.

</details>

---

## 3. Snapshot Isolation, FCW, and `ConflictTable`

Under **Snapshot Isolation + First-Committer-Wins**
([ADR-0005](../adr/0005-snapshot-isolation-first-committer-wins.md)), read-only transactions never
enter `CommitSection`, write skew is permitted, and aborts (`Error::WriteConflict`, SQLSTATE
`40001`) are final at the storage layer.

- **Keys & uniqueness:** Keyed tables (`1..=16` NOT NULL columns) enforce primary keys via
  catalog-owned ordered unique index `Tree::Index(pk_id)`
  ([ADR-0090](../adr/0090-consolidate-primary-key-onto-ordered-unique.md)); keyless tables use
  `RowId`-only FCW. Overlaid duplicates fail immediately with `DuplicateKey` / `UniqueViolation`.
  Storage-level `update` rejects PK changes (`PrimaryKeyChanged`); SQL key updates execute delete +
  insert with a new `RowId`.
- **`ConflictTable` ([ADR-0017](../adr/0017-conflict-table-and-two-horizons.md)):** In-memory
  recent-change table written in **Sequence** and read during validation (zero I/O under
  `CommitSection`), accounted under `MemoryClass::ResidentMeta`
  ([ADR-0088](../adr/0088-unified-memorymanager-for-engine-query-txn-spill.md)) and pruned at
  `conflict_horizon` (4× batch scaling under memory pressure).

| Conflict Space | What It Tracks | Protects Against |
| --- | --- | --- |
| **Rows** | `RowId -> last_commit_ts` (compact `RowId` bitmaps + key filters for chunked commits; [ADR-0081](../adr/0081-large-transactions-are-wal-chunks-with-a-commit.md)) | Lost updates on concurrent row mutations |
| **Unique keys** | Unified `KeySpace::Index*` (PK conflicts map to `ConflictTarget::Key`) | Concurrent inserts/updates claiming the same unique tuple |
| **Symmetric FK existence** | `PrimaryFreed`/`IndexFreed(IndexId)` vs. `PrimaryRef`/`IndexRef(IndexId)` (`Txn::assert_pk_exists` / `assert_unique_index_exists`, savepoint-restored) | Orphaned child rows in either commit order while allowing non-key parent updates |
| **Table & DDL–DML fences** | `CommittedTableId`-gated `CommitValidator` ([`commit_validator.rs`](../../crates/rizzdb-txn/src/txn/commit_validator.rs)), `record_bulk_load`, `last_index_ref_ts` | Concurrent DML/child refs violating `DROP`/`TRUNCATE`/rewrite/constraint validation |

<details>
<summary>Exhaustive DDL–DML conflict contracts (CommitValidator)</summary>

- `ConflictTable`, `RowLockTable`, `TxnLocks`, and `EngineInner::table` accept only
  `CommittedTableId`, preventing staged IDs from entering global tables.
- `ConflictTable::record_bulk_load` fences concurrent writers predating a direct bulk load, and
  `ConflictTable::last_index_ref_ts` provides O(1) `any_index_referenced_after` checks so
  `DROP TABLE` / `TRUNCATE` / table rewrites abort with `40001` if a concurrent child commit
  asserted `key_refs` after `read_ts`.
- Exhaustive `SchemaChange::conflict_contract` and `CatalogChange::conflict_contract` classifiers
  drive both `validate_staged_ddl` (checking `last_mutation` / bulk load /
  `any_index_referenced_after` for `DROP TABLE`, `TRUNCATE`, table rewrites, `NOT NULL` without
  default, `CREATE UNIQUE INDEX`, validated `ADD CHECK`, validated `ADD FOREIGN KEY` child & parent,
  and `VALIDATE CONSTRAINT` table & FK parent) and `Catalog::dml_fences` (`table_dml_fence_version`
  fences all concurrent DML writes **including `WriteOp::Delete`** on unspilled and chunked commits,
  while physical `shape_version` remains puts-only).

</details>

---

## 4. `SnapshotRegistry`, Two Horizons, and Pin Policy

`SnapshotRegistry` ([`crates/rizzdb-txn/src/registry.rs`](../../crates/rizzdb-txn/src/registry.rs))
hands out RAII `SnapshotPin` guards under one leaf lock (`LockClass::Registry`), loading
`visible_ts` and reading monotonic `Clock` (`MonoTime`,
[ADR-0011](../adr/0011-deterministic-io-and-simulation.md)) atomically so no pin can land below an
already-used GC horizon ([ADR-0017](../adr/0017-conflict-table-and-two-horizons.md)).

| Pin Kind | Created By | Horizon Impact & Expiry Policy |
| --- | --- | --- |
| `PinKind::ReadWrite` | `begin()` | Holds both `conflict` and `version`; hard `read_write_limit` default **15 min** -> `SnapshotTooOld` |
| `PinKind::ReadOnly` | `begin_read_only()`, `read_at(ts)` (`SnapshotRegistry::pin_at` is strictly read-only) | Holds `version` only; rejects writes (`ReadOnlyTransaction`); `read_only_guarantee` default **24 h**, revoked older only if retained bytes exceed `retention_budget` (`RetentionBudget::Auto { min_bytes: 1 GiB }` = `max(live_bytes, 1 GiB)` or `Fixed`) |
| `PinKind::Maintenance` | `Build` \| `Checkpoint` \| `Verify` | Holds `version` only; internal, never revoked |

- **GC horizon rules (`Horizons`):** `conflict` = oldest live `ReadWrite` pin (or `visible_ts`);
  `version` = oldest live pin of any kind (`version <= conflict`). MVCC keeps the newest version
  `<= H` (unless tombstone) plus all `> H`; tombstones drop only when no older run can hold the row.
  LSM GC also caps at `min(replay_from)` across live `.seg` indexes
  ([ADR-0083](../adr/0083-derived-indexes-are-manifest-registered-segments.md)), and `.blb` GC waits
  for both `version` and `manifest.min_replay_from()`.
- **Revocation & recovery:** Excluded pins are removed immediately and checked via post-read guards
  (`PinState::excluded`). Keeping `SnapshotRegistry::pin_at` strictly read-only preserves monotone
  `(ts, created)` order in `pins.read_write` for `horizons()` prefix expiry. Pins are in-memory
  only; recovery resets `horizon = visible_ts`.

---

## 5. Lock-Hold Invariant and Ranked Lock Hierarchy

Outside `CommitSection`, no lock that `CommitSection` waits for may hold more than
**`WORK_BOUND = 1_024`** items (`LockStats`, asserted in CI; `in_commit_section` exempts bounded
commit work; [ADR-0019](../adr/0019-lock-hold-invariant.md)). Production locks use typed wrappers
(`RankedMutex`, `RankedEngineMutex`, `RankedRwLock`, `KeyedRankedMutex`, `KeyedRankedEngineMutex` in
[`crates/rizzdb-sync/src/locks.rs`](../../crates/rizzdb-sync/src/locks.rs)), enforced statically by
`cargo xtask check-disallowed` (`std_locks`, `unranked_sync_locks`;
[ADR-0119](../adr/0119-automated-trait-conformance-registry-wrapper.md)).

| Rank | Constant(s) | Owner / Role |
| --- | --- | --- |
| `0` | `GATE` | `CloseState` storage gate (outermost entry points only) |
| `1..3` | `CHECKPOINT_RUN`, `GC`, `MAINTENANCE` | Checkpoint serializer, GC pass, representation/index-build maintenance |
| `4..5` | `BULK_GATE`, `COMMIT` | Shared by commits / exclusive for direct `bulk_load`; commit sequencer mutex |
| `6..8` | `STORAGE_MAINT`, `SEG_IO`, `MANIFEST` | LSM flush/compaction serializers (never inside `COMMIT`), keyed `.seg` I/O (`IndexId`), manifest mutex |
| `9..11` | `AUTHORITY`, `LSM`, `ROOT` | Table authority lock, `LsmAuthority::publisher` install mutex, published root cells |
| `12..14` | `SEG_REGISTRY`, `SEG_STATE`, `SEG_PUBLISHED` | `SegmentedIndexStore` registry, live segment state, published segment cell |
| `15..17` | `TABLE_LOCK_SHARD`, `ROW_LOCK_SHARD`, `WAIT_GRAPH` | `RowLockTable` table shards (asc), row shards (asc), deadlock graph (under 1 shard) |
| `18..19` | `LSM_INDEX_STATES`, `LEAF` | `LsmAuthority::index_states`; leaf locks (`Registry`, `Subscription`, `Durability`, etc.) |

<details>
<summary>Runtime rank-checking & equal-rank nesting rules</summary>

- Debug, `--cfg shuttle`, and `--cfg loom` validate acquisition order on a thread-local
  `(rank, Option<key>)` stack (zero-sized no-op in release non-model-checker builds).
- `try_*` checks rank only upon acquisition; `RankedGuard::wait`/`wait_timeout` and `Timed::wait`
  assert no higher or conflicting rank is held across condvar release/re-acquire.
- Equal-rank nesting is permitted *only* at `GATE`, `AUTHORITY`, or keyed locks acquired in strictly
  ascending key order (never arbitrary `LEAF` nesting).

</details>

---

## 6. Pessimistic Row Locks and Deadlock Detection

`RowLockTable` ([`crates/rizzdb-txn/src/lock_table.rs`](../../crates/rizzdb-txn/src/lock_table.rs),
[ADR-0082](../adr/0082-row-locks-in-a-lock-table-of-the-transaction.md)) serializes contended
writers in memory while keeping FCW as the correctness authority. Waiters never block while holding
any ranked engine lock; locks persist until commit/rollback (retained across
`ROLLBACK TO SAVEPOINT`).

### 4-Mode Row Lock Matrix (`LockMode`)

| Mode | SQL Clause / Statement | Compatible With |
| --- | --- | --- |
| `KeyShare` | `FOR KEY SHARE` | `KeyShare`, `Share`, `NoKeyUpdate` |
| `Share` | `FOR SHARE` | `KeyShare`, `Share` |
| `NoKeyUpdate` | `FOR NO KEY UPDATE`, non-key `UPDATE` | `KeyShare` |
| `Update` | `FOR UPDATE`, `DELETE`, unique-index-key `UPDATE` | *(none)* |

- **Statement rules:** `UPDATE` takes `LockMode::Update` only when a non-PK column in a
  constraint-eligible `UNIQUE` ordered index changes value or externalized blob reference, and
  `LockMode::NoKeyUpdate` otherwise; `INSERT` and FK parent checks take no row locks. Supports
  `OF table`, `NOWAIT` / `SKIP LOCKED`, `lock_timeout` (`55P03`), and read-only rejection (`25006`).

<details>
<summary>8-mode table escalation lattice, retry & lazy WaitGraph DFS</summary>

- **8-mode table lattice & escalation:** `TableLockMode` forms
  `{Intent, Escalated} × {KeyShare, Share, NoKeyUpdate, Update}` on `table_shards` (16 shards)
  acquired before `(TableId, RowId)` on `row_shards` (64 shards). All intent pairs are compatible;
  escalated modes obey `LockMode::compatible` against both intent and escalated locks. Above
  `max_row_locks_per_transaction` (`64_000`), a txn escalates to `escalated_from_row` of its
  strongest held/requested mode (e.g., escalating `KeyShare` produces `TableLockMode::KeyShare`,
  staying compatible with concurrent non-key `UPDATE`s). `LockEntry<M>` separates `holders` from
  FIFO `waiters` so canceling/timing out an upgrade reverts to `prev_mode` without dropping the
  weaker lock.
- **Post-wait freshness & retry:** After grant, `Txn::lock_row` checks `assigned_ts` (under
  `sequence_section()`). On `Skipped`, `WriteConflict`, `SnapshotTooOld`, or `Poisoned`, any newly
  acquired/upgraded lock reverts to `prev_mode` via `restore_row_mode` / `restore_table_mode`. For
  first-statement txns, `Txn::rollback_to_fresh_snapshot` resets `TxnMutableState` as one unit with
  a fresh `TxnId` (driven by `SqlSession` when `can_retry_fresh_snapshot()`) for bounded retries,
  else `40001`.
- **Lazy single-shard `WaitGraph`:** Each `WaiterNode` carries `in_wait_graph: AtomicBool` so short
  waits never touch `wait_graph`. Only after `DEFAULT_DEADLOCK_TIMEOUT` (`5 ms`, `0` under `loom`)
  on `Clock` does a waiter lock its single shard (`shard < WAIT_GRAPH`, never nested with
  `WaiterNode::state`), register blockers, and run cycle DFS — on a cycle, unregistering, removing
  itself, running `grant_ready` atomically under that shard lock, and returning `40P01`. Both
  `grant_ready` and immediate in-place upgrades call `refresh_registered_waiters` under the shard
  lock whenever waiters are queued.

</details>

---

## 7. Large Chunked Transactions and Unified `WriteOverlay`

Transactions within `MAX_RECORD` (`16 MiB`) commit in one WAL frame; larger ones spill and commit as
**chunked transactions**
([ADR-0081](../adr/0081-large-transactions-are-wal-chunks-with-a-commit.md)):

- **Unified `WriteOverlay`
  ([`crates/rizzdb-txn/src/txn/overlay.rs`](../../crates/rizzdb-txn/src/txn/overlay.rs)):**
  In-memory `writes` and disk-backed `SpilledWriteSet` (`RZSPLT\0\x01`, opened via `FilePool`,
  [ADR-0106](../adr/0106-unified-bounded-filepool-shared-across-run-and.md)) are private fields.
  Every lookup, streaming scan, index read, facet query, and FK check reads uncommitted state
  through `has_table`, `get`, `contains`, and `table_iter` (`TableWriteIter`: zero-copy
  `Cow::Borrowed` when unspilled, streaming k-way merge when spilled).
- **Budgeted & savepoint-safe spilling:** Charged to `MemoryClass::TxnSpill`
  (`DEFAULT_WRITE_SET_SPILL_BYTES = 4 MiB`, driven by `ConsumerGuard::fair_budget()` and
  `MemoryGuard::try_grow`;
  [ADR-0088](../adr/0088-unified-memorymanager-for-engine-query-txn-spill.md),
  [ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)). Above threshold,
  sorted writes spill to private runs (merging at `> 8` runs); active savepoints split and pin exact
  `(write_runs, key_runs)` boundaries for clean `rollback_to`.
- **Chunked commit & direct L0 install:** Outside `CommitSection`, `commit_chunked` registers
  `WalHold { release_at: None }` under a short shared `bulk_gate`, streams untimestamped
  `KIND_TXN_CHUNK` frames (`<= 4 MiB`, WAL append lock only), and iteratively pre-validates
  conflicts so `CommitSection` checks only the trailing delta. `KIND_TXN_COMMIT` assigns `commit_ts`
  and syncs the span; any pre-commit memtable (`< commit_ts`) flushes first, then pre-built row and
  ordered-index L0 `.run` files (`min_ts == max_ts == commit_ts`) install in one `AddL0Runs`
  manifest edit (`STORAGE_MAINT -> MANIFEST`).

---

## 8. Transactional DDL and Catalog Durability

All synchronous autocommit DDL (`run_autocommit_ddl`, retrying on catalog
`WriteConflict`/`SnapshotTooOld`), multi-statement transactional DDL, and `TRUNCATE` execute through
a single staged overlay engine
([ADR-0060](../adr/0060-transactional-ddl-via-staged-catalog-overlay-and.md)); only async online
ordered-index builds run outside it.

```mermaid
flowchart LR
    ddl["DDL inside Txn"] --> staged["StagedCatalog\n(bit-31 IDs + EphemeralTable\n+ O(1) savepoint undo)"]
    staged -- "commit_with_ddl" --> remap["Remap staged IDs\nto base_count + offset\n(assert zero staged IDs)"]
    remap --> check["Drained CommitSection\nlatest_catalog_version == base_version\n+ CommitValidator checks"]
    check --> wal["WAL: Record::Catalog\nor KIND_CATALOG_AND_COMMIT\n(atomic visible_ts T-1 -> T+1)"]
```

- **Shared definitions & compiled constraints:** `CatalogEntry::def` stores `Arc<TableDef>` shared
  zero-copy across catalog, txns, plans, and scans
  ([ADR-0062](../adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md),
  [ADR-0079](../adr/0079-one-logical-plan-algebra-staged-optimizer-and.md)). `DEFAULT`/`CHECK`
  (`23514`) expressions persist as OID- and `ColumnId`-bound `CatalogExpr` IR in
  `TableDef::constraints` (constant-folding enum literals to `EnumVal`, binding sequences to
  `SequenceId`, and deparsing on demand via `CatalogDeparseCtx`); `rizzdb_funcs::catalog_eval`,
  `rizzdb_exec::check_row_foreign_keys`, and `CompiledTableConstraints` / `InsertFkValidator` unify
  `INSERT`, `UPDATE`, `COPY FROM STDIN`, and FK `SET DEFAULT` enforcement without SQL re-parsing.

<details>
<summary>Staged ID remapping & additive catalog WAL versions (CATALOG_KIND_VERSION_1..16)</summary>

- **Staged ID isolation & remapping:** `Txn` holds `Option<StagedCatalog>` (`None` on DML-only txns)
  with disjoint `STAGED_ID_BIT = 1 << 31` offsets (`0..=MAX_STAGED_OFFSET`, keeping `u32::MAX` as
  `SELF_TABLE_SENTINEL`), `EphemeralTable` for uncommitted tables, and O(1) undo marks for
  `ROLLBACK`/`SAVEPOINT`. `Txn::lock_row` and `record_key_ref` short-circuit on staged tables. At
  `commit_with_ddl` entry, `Txn::remap_staged_ids_to_committed` remaps every staged
  `TableId`/`IndexId`/`SequenceId` across `StagedCatalog` (including `ViewDef::deps`,
  `SequenceDef::owned_by_id`, `CommentTarget`, `TableConstraints::{checks, default_exprs}`, and
  `validated_fk_parents`), `WriteOverlay`, `TxnIndexes`, `key_refs*`, and `StagedBlobs`, asserted
  staged-ID-free (`!cat_rec.change.has_staged_ids()`) before WAL append. Pure DDL writes
  `Record::Catalog` (`CatalogChange::Batch` v7); unspilled mixed DDL+DML writes
  `KIND_CATALOG_AND_COMMIT` v1 (`T` catalog + `T + 1` DML), advancing `visible_ts` atomically from
  `T - 1` to `T + 1`.
- **Chunked spilled staged-DDL (`KIND_CATALOG_AND_COMMIT` v2):** Spilled or large
  (`> MAX_RECORD / 2`) staged-DDL transactions — such as large-table streaming `ALTER TABLE`
  rewrites — remap staged `TableId`s order-preservingly across `SpilledWriteSet` runs without
  rewriting spill files, stream `KIND_TXN_CHUNK` frames outside the commit lock under a `WalHold`,
  commit atomically via `KIND_CATALOG_AND_COMMIT` v2 (`CatalogRecord` at `T` + `TxnCommitRecord` at
  `T + 1`), register newly created derived indexes `Building(T + 1)` inside the first
  `CommitSection` so concurrent ordinary commits capture post-DDL deltas, keep `visible_ts` at
  `T - 1` under `chunked_publish` while streaming bounded-memory `ChunkedL0Builder` runs and
  existing-index deltas (skipping newly registered/dropped derived indexes) outside `CommitSection`,
  and advance `visible_ts` atomically from `T - 1` to `T + 1` inside `publish_chunked_ddl_unlocked`.
- **Catalog WAL evolution
  ([`crates/rizzdb-log/src/codec/mod.rs`](../../crates/rizzdb-log/src/codec/mod.rs)):** Records
  encode at the lowest version supporting their fields (fail-closed on downgrade):
  - **v1–v5:** Core tables/indexes (`v2` storage kind); `default_exprs`/`checks` (`v3`);
    `foreign_keys` (`Restrict` `23001`, `NoAction` `23503`, `Cascade`, `SetNull`, `v4`); keyless
    tables (`0` PK columns, `v5`).
  - **v6–v8:** `CreateTableWithIndexes` (tag `11`, `v6`); `CatalogChange::Batch` (tag `12`, `v7`);
    `ColumnTypeBound` (`SmallInt`, `Int`, `Varchar`, `Char`) & `AddColumnBounded` (tag `13`, `v8`).
  - **v9–v11:** Views (`v9`); schemas & sequences (`v10`); ID-based dependency graph (`v11`:
    `ViewDef` expands `SELECT *` and qualifies sequences at bind time, persisting
    `deps: Vec<ViewDep>` by `(TableId, Option<ColumnId>)`; `SequenceDef::owned_by_id`; 2-phase
    `RESTRICT`/`CASCADE` with `Error::DependentObjectsStillExist` / `2BP01`).
  - **v12–v14:** `validated: bool` constraints + migration-grade `ALTER TABLE` (`RenameTable`,
    `SetColumnDefault`, `Add/DropCheck`, `Add/DropForeignKey`, `RenameConstraint`,
    `ValidateConstraint`, `RenameIndex`; physical type/nullability/PK/backfilled `ADD COLUMN` stream
    rows via `MemoryGuard`-metered `RowSpillBuffer` in `Txn::rewrite_table_streaming` with per-row
    cancellation and atomic fresh-`TableId` swap preserving historical snapshots;
    `ADD/VALIDATE FOREIGN KEY` streams projected FK tuples via `RowSpillBuffer`, `v12`); enums
    (`Create/Alter/DropEnum`, `ViewDep::Enum`, `v13`); partial/expression ordered indexes (tag `6`,
    `v14`).
  - **v15 (`FORMAT_VERSION = 9`):** `ForeignKeyAction::SetDefault` (tag `4`),
    `CatalogChange::SetComment` (tag `36`, 8 `CommentTarget` variants for
    Table/Column/Index/View/ViewColumn/Schema/Enum/Constraint, `MAX_COMMENT_BYTES = 64 KiB`, empty
    normalized to `None`; remapped on `TRUNCATE`/rewrites and cleared on `DROP TABLE` including
    cascaded child FK comments, `DROP COLUMN`, `DROP TYPE`, and savepoint-wrapped
    `DROP`/`RENAME CONSTRAINT`), and structured `ObjectName { schema, name }` encoding with
    exact-case catalog keys and bare schema-scoped `IndexDef::name`.
  - **v16 (`FORMAT_VERSION = 10`):** First-class `SequenceId(u32)` (`SequenceDef::id`,
    `ViewDep::Sequence { id }`, `DropSequence { id, name }`), and unified binary `CatalogExpr` IR
    (tags `0..=16`, adding `RowCompare`, `RowInList`, `SequenceRef`) for `TableConstraints::checks`,
    `TableConstraints::default_exprs`, and `SchemaChange::SetColumnDefault` with exact `EnumTypeId`,
    `SequenceId`, and `ColumnId` dependency tracking on drops, renames, and rewrites.

</details>

---

## 9. Savepoints, Transactional `GucStack`, Sessions, and Engine Close

- **Savepoints:** `rizzdb_query::SqlSession` layers named SQL savepoints over `TxnSavepoint`
  (`SAVEPOINT` shadows duplicates; `RELEASE` pops matching + newer; `ROLLBACK TO` restores and
  re-captures, unwinding DML, spilled write runs, `key_refs`, and staged DDL while keeping row
  locks). Statement atomicity uses RAII `StmtSavepointGuard` (rolls back on error or unwind).
- **4-state `GucStack` (`SessionGucs`):** Per-GUC frame stack (`Save`, `Local`, `Set`, `SetLocal`
  with `nest_level`, `prior`, `masked`) for `search_path`, `statement_timeout`, `lock_timeout`,
  `TimeZone`, etc., driven by `at_start_txn`/`new_nest_level`/`at_eoxact`. `SET LOCAL` outside a txn
  emits `25P01` and no-ops; rollbacks and `SET LOCAL` commits enqueue `GUC_REPORT` updates sent as
  `pgwire` `ParameterStatus` frames
  ([ADR-0058](../adr/0058-layered-sql-dialect-postgresql-compatibility.md)).
- **Owned sessions & graceful close:** `Txn<'e>` holds `EngineRef<'e>` (`Borrowed` or
  `Shared(Arc<EngineInner>)`), yielding `OwnedTxn = Txn<'static>`. `Engine::session()` returns a
  `Clone + Send + Sync + 'static` `Session` (`begin`, `begin_read_only`, `read_at(ts)` for resumable
  portals, `is_closed`). `Engine::close(self) -> Result<()>` (and `Drop`) sets `CloseState::closed`,
  acquires the storage gate (`rank::GATE = 0`) exclusively as a barrier and releases it immediately
  (avoiding deadlock with `stop_tasks`), lets an active compaction job finish, joins workers, seals
  the WAL inside `CommitSection` (checking `closed` before timestamp assignment), and returns the
  first seal or unresolved background error. Active txns finish reading; new `begin*`/commits return
  `Error::Closed`; the directory `LOCK` drops only with the final `Arc<EngineInner>`.
