---
id: ISS-609p
title: "Inventory and reduce the transaction layer's state machines"
status: done
priority: P2
milestone: MS-0039
depends: []
created: 2026-12-15
closed: 2026-12-17
---

# ISS-609p — Inventory and reduce the transaction layer's state machines

## Goal

The transaction layer combines at least eight state machines and gates (engine close, bulk gate, commit fence, sidecar phase, index lifecycle, index build state and others). Inventory them with their transitions and interactions, and merge what can be merged toward one engine lifecycle and one schema-change lock per table.

## Outcome

### State Machine and Gate Inventory (`crates/rizzdb-txn`)

Documented in `crates/rizzdb-txn/src/lib.rs` with lock ranks, states, transitions, and interactions:

1. **Engine lifecycle & storage gate (`CloseState`, `close.rs`, rank 0):** `Open -> Poisoned | Closed` (`poisoned` + `closed` flags + re-entrant per-thread `RwLock` barrier). Guards every storage/help/checkpoint/maintenance entry point (`ADR-0039`).
2. **Commit fence & bulk gate (`CommitFence`, `commit_fence.rs`, rank 4 → rank 5):** Shared `bulk_gate` + `CommitSection` for normal/DDL commits; exclusive `bulk_gate` + drained section for direct manifest installs (`bulk_load`, `ADR-0051`).
3. **Group-commit pipeline (`LeaderState` + `CommitPipeline`, `pipeline.rs`):** `assigned_ts -> durable_ts -> visible_ts` with durability leader `fsync` and flat-combining publish (`ADR-0023`).
4. **Catalog & index lifecycle (`catalog::Lifecycle`, `RootCell<CatalogSnapshot>`, `catalog.rs`):** `Created -> Ready | Failed | Dropped` published atomically on `CommitSection` (`ADR-0060`).
5. **Ordered-index online builds (`IndexBuilds`, `build::Phase`, `build.rs`, leaf lock):** Single map `IndexId -> Active(BuildJob) | Failed(Error)` driving `Start -> Backfill -> MergeSpills -> CatchUp -> Install -> Ready` (`ADR-0030`).
6. **Sidecar lifecycle (`SidecarPhase<Op>`, `sidecar.rs`):** Unified FTS and JSON-bitmap sidecar state machine (`Empty -> Building -> Ready | Dropped`).
7. **Bitmap representation control (`rizzdb_index::Control`):** Async/sync bitmap build, catch-up, and retirement lifecycle.
8. **LSM memtable & flush (`lsm/memtable.rs`, `lsm/flush.rs`):** `Active -> Frozen -> Flushing -> Installed` coordinated with `Manifest` (rank 6) and `SnapshotRegistry` horizons.
9. **Row lock table (`RowLockTable`, `lock_table.rs`, leaf sharded lock):** Per-row `Shared`/`Exclusive` locks with FIFO waiters, wait-for-graph deadlock detection, timeout/cancel wakeup, and per-table escalation (`ADR-0082`).
10. **Background settle tracker (`SettleState`, `settle.rs`):** Tracks maintenance task convergence for `Engine::settle`.

### Reductions Completed

- **Unified engine lifecycle (`CloseState` + `poisoned`):** Folded `EngineInner::poisoned: AtomicBool` into `CloseState` (`is_poisoned()`, `poison()`, `poison_flag()`, `check_live()`, and `EngineInner::poison_on_unwind()`), eliminating the split two-flag liveness checks across `commit_fence.rs`, `ddl.rs`, `bulk_load.rs`, `checkpoint_capture.rs`, `fts.rs`, `json_bitmap.rs`, `txn/ddl.rs`, and `lib.rs`.
- **Merged `IndexBuilds` two-mutex maps into one state map:** Replaced `builds: Mutex<BTreeMap<IndexId, Arc<EngineMutex<BuildJob>>>>` + `build_failures: Mutex<BTreeMap<IndexId, Error>>` with a single leaf-locked `entries: Mutex<BTreeMap<IndexId, IndexBuildEntry>>` (`Active(BuildJob) | Failed(Error)`), eliminating one mutex and making `Active -> Failed` and DDL drop transitions atomic (`apply_ddl_drops` returns detached active jobs for post-section spill-file retirement).
- **Schema-change serialization:** Confirmed that all DDL paths already serialize through the single drained `CommitFence::enter_ddl` barrier (`ADR-0060`) rather than per-table ad-hoc DDL locks, so no additional per-table DDL lock was needed.

