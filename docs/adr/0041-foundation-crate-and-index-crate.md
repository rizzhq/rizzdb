# 0041. A foundation crate below the engine, and indexes in their own crate

- **Status:** Proposed
- **Date:** 2026-11-26
- **Phase / spec:** [phase-29c-index-crate](../specs/phase-29c-index-crate.md)
- **Related:** ADR 0016 (synchronous maintenance, non-blocking reads), ADR 0019 (lock-hold
  invariant), ADR 0024 (narrow table traits), ADR 0029 and 0030 (ordered indexes and their
  build), ADR 0035 (bitmap indexes are the only synchronous representation); README
  invariants 1, 2, 5 and 7; P2 decision log rows 82 and 87

## Context

`nexdb-txn` holds the engine and, inside it, everything about secondary indexes: about 6 400
of its production lines. Three of the five post-P2 reviews asked for indexes and facets to
leave it as `nexdb-index`, and the user decided on a **full** extraction: everything about
indexes and facets except engine glue (row 87).

The index code cannot simply move. Its writer, its published roots and the synchronous-apply
machinery use the engine's concurrency foundation on every operation: the loom switch
(`sync.rs`), the lock classes, statistics, rank checks and the commit-section flag
(`locks.rs`), the clock seam (`clock.rs`), the published-root cell (`RootCell`) and the commit
stream (`Subscription`, `Published`). The catalog, the LSM publication and every engine lock
use the same items. A crate that holds indexes must therefore sit above a layer that holds
this foundation, and the engine must sit above both.

A design study of the code (2026-11-26) found no mutual dependency that needs a new trait
object on the commit path: the publish step keeps calling `SyncReps::apply` directly, and the
index code reads rows through a generic parameter.

## Decision

1. **A foundation crate, `nexdb-base`,** below the engine and the indexes. It depends on
   `nexdb-core` and `nexdb-log` (a published commit carries a `Record`), and on `loom` under
   `cfg(loom)`. It holds, and nothing else:
   - `sync`: the loom switch;
   - `locks`: `LockClass`, `LockStats`, the rank checks, `WORK_BOUND`, the wait histogram, the
     commit-section flag (`SECTION`, `SectionGuard`, `enter_commit_section`,
     `enter_cross_check`, `in_commit_section`) and the WAL-rollover state that the section
     guard resets (`Rollover`, read and set through two functions);
   - `clock`: `Clock`, `MonoTime`, `SystemClock`, `SimClock`;
   - `cell`: `RootCell`;
   - `stream`: `Subscription`, `Published`, `publish_to`.
2. **Dependency direction:** `nexdb-core ← nexdb-log ← nexdb-base ← nexdb-index ← nexdb-txn`,
   with `nexdb-lsm` beside them under `nexdb-txn`. `nexdb-index` names no engine type and does
   not depend on `nexdb-lsm`.
3. **`nexdb-index` holds everything about indexes that is not engine glue:** the persistent
   structures (`PMap`, `PBitmap`); the representation contract (`RepId`, `Root`, `LiveRoot`,
   `Lifecycle`, `RepControl`, `RepShared`); the synchronous-apply machinery (`SyncWriter`,
   `SyncReps`, `try_attach`, `catch_up`); the bitmap index (roots, value codes, the writer and
   its prune install, keep sets); the index file format and its persistence decisions; the
   loading of representations at recovery; the facet request types and their set algebra; the
   ordered-index key encoding and deltas.
4. **Engine glue stays in `nexdb-txn`, and is defined as:** every `impl EngineInner` block
   and every `impl Txn` block. That is the prune pass loop (`prune_position`), the handover
   state machine (`handover_attempt` and its retries), the bitmap, facet and ordered read
   methods of a transaction (catalog validation, the coverage wait, the write-set overlay),
   the online ordered-index build (`build.rs`), DDL and recovery's calls. About 1 300
   production lines plus `build.rs`. These blocks take the commit and maintenance sections,
   subscribe to the commit stream and hold the engine's guards; moving them needs host traits
   that restructure how those guards are held, which is a redesign with its own loom models,
   not part of this decision.
5. **Rows are read through a generic `RowSource`** defined in `nexdb-index` and implemented in
   `nexdb-txn` for the table reader. It is a type parameter with an associated cursor type, so
   no call gains dynamic dispatch or an allocation, and every read happens at the same point
   and under the same locks as before.
6. **The section guard's reset of the rollover state keeps its order.** The state moves down
   beside the flag it is reset with; `enter` and the guard's `drop` keep their statements, in
   their order, with their `cfg`s. `CheckedVfs`, which reads and sets the state, stays in the
   engine.
7. **`nexdb-txn`'s public API does not change.** It re-exports the index and foundation types
   that `nexdb-query` and `nexdb-bench` name through it; its `locks` module re-exports an
   explicit list, so the commit-section functions that become `pub` in the foundation are not
   reachable through the engine's API. They are `#[doc(hidden)]`: any crate that depends on
   the foundation can mark a thread as inside the commit section, which is acceptable while
   the workspace is unpublished and is revisited with P4's facade crate.
8. **Tests.** Tests that create an engine stay in `nexdb-txn` and reach index internals
   through a `nexdb-index/testing` feature; tests and loom models that need only index or
   foundation types move with their code.

## Alternatives considered

- **Foundation items inside `nexdb-index`:** the wrong owner. Every engine lock, the catalog
  cell and the LSM publication would import their primitives from the index crate.
- **Foundation in `nexdb-core`:** core is the data model, used by the query crate and the
  reference model; it would gain a loom `cfg` and an enumeration of engine lock classes.
- **Foundation in `nexdb-log` or `nexdb-lsm`:** the first is the durability crate and has no
  loom build; the second would make the index crate depend on the LSM for nothing else, and
  the LSM deliberately takes a function pointer instead of naming engine locks.
- **A dependency-free foundation without the commit stream:** then `SyncReps`, `try_attach`
  and their loom models stay in the engine and the index crate holds only the `SyncWriter`
  trait; about 335 more lines stay, a narrowing of the user's decision.
- **A registered callback or a wrapper guard for the rollover reset:** a process global and an
  indirect call on every commit, or an order kept only by convention.
- **A thin extraction** (the leaf structures, the file format, the algebra; 29 % of the index
  code): recommended by the coordinator for its low risk, not chosen by the user (row 87).
- **Moving the glue too, through host traits:** see decision 4.

## Consequences

- The workspace gains two crates. The index code can be read, tested and later extended
  (other index kinds) without the engine; its unit tests and four loom models build without
  it.
- About 5 200 production lines move (about 740 to the foundation, about 4 450 to the index
  crate) and 350–500 are added (the `RowSource` adapter, facet glue, re-exports, accessors for
  the tests). P3's line-count criterion has to absorb that.
- Small non-generic functions on hot paths (`ranked`, `in_commit_section`, the section guard,
  `MonoTime`, `PBitmap::contains`) become cross-crate calls and get `#[inline]`; the phase
  reports commit latency before and after.
- Several preparatory changes are not pure moves (the facet algebra's separation from the
  transaction, the prune hook's storage, keep sets computed from a batch); each is pinned by
  named tests in the phase spec before any file moves.
- The engine's two-crate loom switch (`nexdb-base` and the LSM's own) select the same `loom`
  types; unifying them is left for later.
- Revisit decision 4 when a second index kind or P4's server needs the prune or handover
  loops outside the engine, and decision 7's `#[doc(hidden)]` with the facade crate.

## Amendments

None.
