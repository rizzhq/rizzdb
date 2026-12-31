---
id: ADR-0041
title: "A foundation crate below the engine, and indexes in their own crate"
status: accepted
created: 2026-11-26
note: "(Phase 29c; implemented by its items 1–7: `rizzdb-base` and `rizzdb-index`)"
issues: [IS-qxqz, IS-0cx5, IS-0rvc, IS-mgeg, IS-sybs, IS-b4a6, IS-0brb, IS-d0dh, IS-kwcs, IS-bxvb, IS-5twg, IS-gax7, IS-6h4b, IS-529n, IS-8z82, IS-c47c, IS-ga3a, IS-vnvk, IS-tp5z]
---

# ADR-0041 — A foundation crate below the engine, and indexes in their own crate

- **Status:** Accepted (2026-11-26, by the coordinator under delegation, P2 decision log row 91; two review rounds, [log](../archive/phases/logs/phase-29c-log.md))
- **Date:** 2026-11-26
- **Phase / spec:** [phase-29c-index-crate](../archive/phases/phase-29c-index-crate.md)
- **Related:** ADR-0016 (synchronous maintenance, non-blocking reads), ADR-0019 (lock-hold
  invariant), ADR-0022 (persisted representations), ADR-0024 (narrow table traits), ADR-0029
  and 0030 (ordered indexes and their build), ADR-0035 (bitmap indexes are the only
  synchronous representation); README invariants 1, 2, 5 and 7; P2 decision log rows 82, 87
  and 90
- **Amends** (a dated entry in each, in the commit that makes the change: the cut where a cut
  changes what the ADR describes, else the move): 0016 and 0035 (where the synchronous
  framework lives; the framework trait names the one concrete writer through a provided
  method `index_writer`), 0019 (the commit-section flag, `LockClass`, `rank` and
  `WORK_BOUND` live in the foundation; the flag's functions are public there), 0022 (the
  rewrite rule, load, replay and settle live in the index crate), 0024 (a second, narrower
  read contract `RowSource`; `Gc::retained_values` and `Applied` name two plain data types of
  the index crate), 0029 and 0030 (the ordered core and `IndexDelta` live in the index crate),
  0031 and 0032 (line-number citations become symbols; 0032's facet algebra changes crate)

## Context

`rizzdb-txn` holds the engine and, inside it, everything about secondary indexes: about 6 400
of its production lines. Three of the five post-P2 reviews asked for indexes and facets to
leave it as `rizzdb-index`, and the user decided on a **full** extraction: everything about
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

1. **A foundation crate, `rizzdb-base`,** below the engine and the indexes. It depends on
   `rizzdb-core` and `rizzdb-log` (a published commit carries a `Record`), and on `loom` under
   `cfg(loom)`. It holds, and nothing else:
   - `sync`: the loom switch;
   - `locks`: `LockClass`, `LockStats`, the rank checks, `WORK_BOUND`, the wait histogram, the
     commit-section flag (`SECTION`, `SectionGuard`, `enter_commit_section`,
     `enter_cross_check`, `in_commit_section`) and the WAL-rollover state that the section
     guard resets (`Rollover`, read and set through two functions);
   - `clock`: `Clock`, `MonoTime`, `SystemClock`, `SimClock`;
   - `cell`: `RootCell`;
   - `stream`: `Subscription`, `Published`, `publish_to`.
2. **Dependency direction:** `rizzdb-core ← rizzdb-log ← rizzdb-base ← rizzdb-index ← rizzdb-txn`,
   with `rizzdb-lsm` beside them under `rizzdb-txn`. `rizzdb-index` names no engine type and does
   not depend on `rizzdb-lsm`; it depends directly on `rizzdb-core`, `rizzdb-log` (the recovery
   plan, the manifest's derived entries, the `Vfs`, the codec), `rizzdb-base`, `roaring`,
   `crc32c`, and `loom` under `cfg(loom)`. **Enforced by a lint:** only `rizzdb-txn` depends on
   `rizzdb-index`, and only `rizzdb-index` and `rizzdb-txn` depend on `rizzdb-base`
   (`cargo tree`, in `check-disallowed.sh`).
3. **`rizzdb-index` holds everything about indexes that is not engine glue:** the persistent
   structures (`PMap`, `PBitmap`); the representation contract (`RepId`, `Root`, `LiveRoot`,
   `Lifecycle`, `RepControl`, `RepShared`); the synchronous-apply machinery (`SyncWriter`,
   `SyncReps`, `try_attach`, `catch_up`); the bitmap index (roots, value codes, the writer and
   its prune install, keep sets); the index file format and its persistence decisions; the
   loading of representations at recovery; the facet request types and their set algebra; the
   ordered-index key encoding and deltas.
4. **Engine glue stays in `rizzdb-txn`, and is a closed list,** not "whatever sits in an
   engine `impl`": the prune *pass* (`maintain_index`, `prune_indexes`, `prune_index`,
   `prune_position`'s loop: root load, batch selection, the hook, the retained-values read,
   taking the maintenance section); the handover state machine (`handover_step`,
   `handover_attempt`, its retries and restarts, `SyncBuild`); a transaction's bitmap, facet
   and ordered read methods (catalog validation, the coverage wait, the write-set overlay,
   fetch and merge); the online ordered-index build (`build.rs`); `request_rebuild`, the
   index state accessors and `IndexBuild`; and **call sites that contain no index logic:**
   DDL, recovery, the checkpoint capture, the commit path's ordered-index writes, statistics
   and coverage accessors, the `RowSource` adapter and gated test support.
   These take the commit and maintenance sections, subscribe to the commit stream and hold
   the engine's guards; moving them needs host traits that restructure how those guards are
   held, a redesign with its own loom models, not part of this decision. **What needs none of
   that moves even though it sits in such a block today:** the prune *install step* (the epoch
   check, the install, the publication, the `catch_unwind` with its disconnect and retire)
   needs only the synchronous set, the lock statistics and counters, as `try_attach` does,
   and becomes a function of the index crate that the engine's pass and the loom models both
   call. The phase spec caps the residue (in production lines, by block) and the log reports
   it.
5. **Rows are read through a generic `RowSource`** defined in `rizzdb-index` and implemented in
   `rizzdb-txn` for the table reader. It is a type parameter with an associated cursor type, so
   no call gains dynamic dispatch or an allocation, and every read happens at the same point
   and under the same locks as before.
6. **The section guard's reset of the rollover state keeps its order.** The state moves down
   beside the flag it is reset with; `enter` and the guard's `drop` keep their statements, in
   their order, with their `cfg`s. `CheckedVfs`, which reads and sets the state, stays in the
   engine.
7. **Invariants that crate privacy enforced are enforced by the dependency lint.** The
   single-writer rule of the synchronous set (ADR-0016), the rule that only the commit path
   sets the section flag (ADR-0019) and the publication protocol's entry points
   (`SyncReps`' mutators, `RootCell::swap`, `RepShared`'s attach, disconnect and reset, the
   prune install) were `pub(crate)` in one crate; they are now `pub` between three. Decision
   2's lint (direct normal, dev and build edges from `cargo metadata`, a crate's dev edge to
   itself excepted) keeps every caller that names these crates inside `rizzdb-index` and
   `rizzdb-txn`. **A residual remains:** types that `rizzdb-txn` re-exports (`Subscription`,
   `Published`, `LockStats`, `SyncStats`, `Lifecycle`) carry their now-public methods to the
   crates above. Those methods are `#[doc(hidden)]`, and a second lint rule forbids
   `rizzdb-query` and `rizzdb-bench` to call them.
8. **`rizzdb-txn`'s public API does not change.** It re-exports the index and foundation types
   that `rizzdb-query` and `rizzdb-bench` name through it; its `locks` module re-exports an
   explicit list, so the commit-section functions that become `pub` in the foundation are not
   reachable through the engine's API. They are `#[doc(hidden)]`: any crate that depends on
   the foundation can mark a thread as inside the commit section, which is acceptable while
   the workspace is unpublished and is revisited with P4's facade crate.
9. **Tests.** Tests that need an engine stay in `rizzdb-txn` and reach index internals
   through a `rizzdb-index/testing` feature. Tests and loom models that need only index or
   foundation types move with their code; the index file's decode-rule tests are first made
   independent of an engine so that they move with the reader.

## Alternatives considered

- **Foundation items inside `rizzdb-index`:** the wrong owner. Every engine lock, the catalog
  cell and the LSM publication would import their primitives from the index crate.
- **Foundation in `rizzdb-core`:** core is the data model, used by the query crate and the
  reference model; it would gain a loom `cfg` and an enumeration of engine lock classes.
- **Foundation in `rizzdb-log` or `rizzdb-lsm`:** the first is the durability crate and has no
  loom build; the second would make the index crate depend on the LSM for nothing else, and
  the LSM deliberately takes a function pointer instead of naming engine locks.
- **A generic `Subscription<T>` in a foundation that does not depend on `rizzdb-log`:** the
  stream type needs `Record` only for one helper, so this is possible; but then `Published`,
  the commit stream's record that the checkpoint capture and the shadow validator also
  consume, has to live in the index crate (the wrong owner) or be defined twice. One
  dependency edge with no cycle is the smaller cost.
- **A dependency-free foundation without the commit stream:** then `SyncReps`, `try_attach`
  and their loom models stay in the engine and the index crate holds only the `SyncWriter`
  trait; about 335 more lines stay, a narrowing of the user's decision.
- **A registered callback for the rollover reset:** a process global and an indirect call on
  every commit; an unregistered callback silently never resets.
- **A wrapper guard in the engine that resets the rollover state:** it would keep the WAL
  concept out of the foundation (the two thread-local stores have nothing between them, so
  their order is immaterial), but any caller of the foundation's own enter functions would
  skip the reset; keeping the reset inside the one guard makes that impossible.
- **A thin extraction** (the leaf structures, the file format, the algebra; 29 % of the index
  code): recommended by the coordinator for its low risk, not chosen by the user (row 87).
- **Moving the glue too, through host traits:** see decision 4.

## Consequences

- The workspace gains two crates. The index code can be read, tested and later extended
  (other index kinds) without the engine; its unit tests and four loom models build without
  it.
- About 5 200 production lines move (about 770 to the foundation, about 4 450 to the index
  crate) and about 700 are added (the `RowSource` adapter, facet glue, the install step's
  signature, re-exports, the two crates' roots). **P3's criterion "the production line count
  goes down" is at risk from this decision:** the phase spec states the expected total, and
  the milestone close reports the measured one against the P3 baseline whichever way it
  falls.
- The foundation is not concept-free: `LockClass` names the engine's lock classes and
  `Rollover` the WAL's segment states. They are there because the checks that use them must
  sit below the index crate.
- The index crate's `SyncStats` keeps the commit pipeline's wait counters it holds today.
- Small non-generic functions on hot paths (`ranked`, `in_commit_section`, the section guard,
  `MonoTime`, `PBitmap::contains`) become cross-crate calls and get `#[inline]`; the phase
  reports commit latency before and after.
- Several preparatory changes are not pure moves (the facet algebra's separation from the
  transaction, the prune hook's storage, keep sets computed from a batch); each is pinned by
  named tests in the phase spec before any file moves.
- The engine's two-crate loom switch (`rizzdb-base` and the LSM's own) select the same `loom`
  types; unifying them is left for later.
- Revisit decision 4 when a second index kind or P4's server needs the prune or handover
  loops outside the engine, and decision 8's `#[doc(hidden)]` with the facade crate.

## Amendments

### 2026-11-28, Phase 29c items 4–5 review: the lint as built

Review of items 4–5, findings 1, 4, 5 and 12 ([phase log](../archive/phases/logs/phase-29c-log.md)).
The body is unchanged; what it says differently from the lint as built:

- **Decision 2 says `cargo tree`;** the lint reads the direct edges of every workspace member
  from `cargo metadata --no-deps` (normal, dev and build, every target; path, registry and
  git dependencies alike, by name), as the phase spec says. It also allow-lists the outgoing
  edges of the two crates (`rizzdb-base`: `rizzdb-core`, `rizzdb-log`, `loom`; `rizzdb-index`:
  those, `rizzdb-base`, `roaring`, `crc32c`, and in dev `rizzdb-seed`, `proptest`, `rand`,
  `rand_chacha`), so "does not depend on `rizzdb-lsm`" is checked, and fails if a manifest
  outside the workspace's members names either crate.
- **Decision 7's second rule** forbids more than calls: `rizzdb-query` and `rizzdb-bench` name
  none of the re-exported types with hidden methods (`Subscription`, `Published`,
  `LockStats`, `WaitHistogram`, `Timed`) nor `subscribe_at_current`, and call none of the
  distinctive hidden methods on any receiver (`WaitHistogram`'s recorder is `record_wait` for
  this); comments and literals are not code. A call by a generic name (`push`, `lock`) needs
  a value of such a type, which those crates cannot obtain without naming one.
- **Decision 8's explicit list** of `rizzdb_txn::locks` is checked: that module re-exports
  exactly its six items, and no other file of `rizzdb-txn` re-exports from
  `rizzdb_base::locks` but the crate root's `WaitHistogram`.

### 2026-12-09, IS-qxqz

Extended the `cargo xtask check-disallowed` dependency-direction rule (`tools/xtask/src/lint.rs`,
`WORKSPACE_DAG`) from checking only `rizzdb-base` and `rizzdb-index` edges to enforcing the
complete workspace-to-workspace dependency allow-list across all 15 workspace crates (normal and
dev edges; a crate's dev edge to itself remains excepted, and `rizzdb-base`/`rizzdb-index` keep
their external-dependency allow-lists). Any unrecognized workspace crate or unapproved cross-layer
edge now fails `xtask` with a pointer to update `WORKSPACE_DAG` and amend this ADR, proven by
`tests/fixtures/deps/edges.txt`.

### 2026-12-10, IS-0cx5

Extracted the PostgreSQL v3.0 wire protocol server, HTTP `/metrics` exporter, TLS (`rustls`)
feature, and `rizzdb-server` binary out of `crates/rizzdb` into a dedicated `crates/rizzdb-server`
crate layered above `rizzdb` (`rizzdb-server -> {rizzdb, rizzdb-core, rizzdb-log, rizzdb-query,
rizzdb-txn}`), leaving `rizzdb` purely embedded with zero TLS/server dependencies (`DatabaseMetrics`
stays in `rizzdb` for embedded observability and ecosystem crates `rizzdb-otel` /
`rizzdb-demo-shop`). Updated `WORKSPACE_DAG` in `tools/xtask/src/lint.rs` and
`tests/fixtures/deps/edges.txt` so `rizzdb -> rizzdb-server` and `rizzdb-server -> rizzdb-lsm`
are statically rejected.

### 2026-12-10, IS-0rvc

Extracted the pure SQL frontend (`lexer`, `parser`, `describe`, `binder`, and `LogicalPlan` IR)
out of `crates/rizzdb-query` into a dedicated `crates/rizzdb-sql` crate layered directly above
`rizzdb-core` (`rizzdb-sql -> {rizzdb-core}`, `rizzdb-query -> {rizzdb-core, rizzdb-sql,
rizzdb-txn}`), consuming catalog metadata exclusively through the narrow `CatalogLookup` trait.
Updated `WORKSPACE_DAG` and `std_locks` in `tools/xtask/src/lint.rs` and
`tests/fixtures/deps/edges.txt` so `rizzdb-sql -> rizzdb-txn` and `rizzdb-sql -> rizzdb-index`
are statically rejected, locking SQL parsing, binding, and logical lowering free of storage or
sidecar-index coupling.

### 2026-12-10, IS-mgeg

Extracted a shared zero-dependency bounded HTTP/1.1 transport crate (`crates/rizzdb-http`) with no
workspace or external dependencies (`rizzdb-http -> {}`), consolidating the duplicated raw TCP
request parsers and keep-alive loops previously copied across `rizzdb-events`, `rizzdb-otel`, and
`rizzdb-demo-shop`. Updated `WORKSPACE_DAG` in `tools/xtask/src/lint.rs` (18 crates) and
`tests/fixtures/deps/edges.txt` so only those three ecosystem crates depend on `rizzdb-http`, while
`rizzdb-http -> rizzdb-core` and `rizzdb -> rizzdb-http` are statically rejected (keeping the
embedded `rizzdb` facade free of HTTP transport code).

### 2026-12-11, IS-sybs

Moved exploratory, non-core crates (`rizzdb-events`, `rizzdb-otel`, and `rizzdb-http`) out of
`crates/` and the root Cargo workspace into a standalone workspace under `experimental/`
(`experimental/Cargo.toml`, excluded from root `Cargo.toml` members). Removed the `events`
dependency from `crates/rizzdb` so production `rizzdb` and `rizzdb-server` binaries never compile
or link experimental code. Updated `WORKSPACE_DAG` (15 root workspace crates) and `edge_violates`
in `tools/xtask/src/lint.rs` plus `tests/fixtures/deps/edges.txt` so core production crates cannot
depend on `EXPERIMENTAL_CRATES` (only `rizzdb-demo-shop` and `rizzdb-bench` retain temporary path
dependencies until `MS-0022` decouples the demo over `pgwire`). CI `fast` checks compilation of
`experimental/` via `cargo check --manifest-path experimental/Cargo.toml --all-targets` without
gating core work on experimental test matrices.

### 2026-12-14, IS-b4a6

Renamed the concurrency and publication crate `crates/rizzdb-base` to `crates/rizzdb-sync` to
match its actual layer and role (`rizzdb-core ← rizzdb-log ← rizzdb-sync ← rizzdb-index ← rizzdb-txn`):
it sits above both `rizzdb-core` and `rizzdb-log` and holds `sync` (`loom`/`shuttle` switch),
`locks`, `cell`, `stream`, and `clock`, depended on exclusively by `rizzdb-index` and `rizzdb-txn`.
Updated `WORKSPACE_DAG`, lock re-export checks, and fixtures in `tools/xtask/src/lint.rs` and
`tests/fixtures/`, plus living documentation (`README.md`, `docs/architecture.md`, `docs/testing.md`).
All dependency-direction and hidden-call invariants of ADR-0041 remain unchanged.

### 2026-12-15, IS-0brb

`crates/rizzdb-exec`, the new query engine (ADR-0079), sits directly above `rizzdb-core` and
`rizzdb-sql`; the storage crate it reads through joins its edges with the first slice that
reads tables. `rizzdb-query` depends on it optionally, under its `testing` feature only, to run
the old-versus-new differential; production builds of the old engine do not link it.

### 2026-12-15, IS-d0dh

`rizzdb-query` depends on `rizzdb-exec` unconditionally: the scalar functions and the regex
engine moved there, and the old engine calls them, so each function has one implementation
until the switch.

`rizzdb-exec` now depends on `rizzdb-txn` as well: its `Storage` trait (ADR-0079) is
implemented for `Txn` in `rizzdb-exec`, the crate that defines it.

### 2026-12-15, IS-kwcs

`rizzdb-exec` takes `rizzdb-seed` as a dev-dependency: the column kernels of the aggregates
(`kernels`, `aggregator`, `distinct`) moved into it with their seeded property tests, so both
engines fold with one implementation until the switch.

### 2026-12-18, IS-bxvb

Added `crates/rizzdb-store` directly below `rizzdb-txn` in the workspace DAG (`ADR-0091`):
`rizzdb-store` depends on `rizzdb-sync`, `rizzdb-core`, `rizzdb-log`, and `rizzdb-lsm` (dev:
`rizzdb-seed`), and only `rizzdb-txn` depends on `rizzdb-store`. `rizzdb-sync` is now depended on
by `rizzdb-index`, `rizzdb-store`, and `rizzdb-txn`. Updated `WORKSPACE_DAG`, lint scopes, and
`tests/fixtures/deps/edges.txt` in `tools/xtask/src/lint.rs`, plus `SUPPORT_FILES` in
`tools/xtask/src/count.rs`.

### 2026-12-19, IS-5twg

`rizzdb-bench` takes an optional dependency on `rizzdb-model` gated exclusively under its `verify`
feature so the whole-engine deterministic simulator (`rizzdb-experiment sim`) checks snapshot reads,
range scans, and commits directly against the normative MVCC model without adding `rizzdb-model` to
plain benchmark or production builds. Updated `WORKSPACE_DAG` in
`tools/xtask/src/lint/deps_rules.rs`.

### 2026-12-24, IS-gax7

Allowed `rizzdb-demo-shop -> rizzdb-server` as a `dev-dependency` in `WORKSPACE_DAG`
(`tools/xtask/src/lint/deps_rules.rs`) so `crates/rizzdb-demo-shop/tests/pgwire_decoupled.rs` can
spawn a live `rizzdb-server` in-process to verify the stateless `pgwire` storefront, checkout,
analytics, and OTel `/metrics` stack without adding `rizzdb-server` to production `demo-shop`
binaries.

### 2026-12-27, IS-6h4b

Moved `rizzdb-demo-shop` from `crates/rizzdb-demo-shop` to `demo/shop` (retaining root workspace
membership so CI and deploy builds share `target/`), inlined its bounded HTTP/1.1 server into
`demo/shop/src/http_server.rs`, and retired `experimental/rizzdb-events` (`ADR-0114`). Updated
`WORKSPACE_DAG` in `tools/xtask/src/lint/deps_rules.rs` and `tests/fixtures/deps/edges.txt` so
`rizzdb-demo-shop` depends solely on `rizzdb` (dev: `rizzdb-server`) with zero experimental
dependencies, and removed `rizzdb-bench -> rizzdb-events`.

### 2026-12-27, IS-529n

Moved demo OpenTelemetry persistence (`otel_spans`, `otel_logs`, `otel_metrics` with `ORDERED`,
`BITMAP`, and `FULLTEXT` indexes plus OTLP `/v1/{traces,logs,metrics}` ingest) into `demo/shop`
over `pgwire` (`demo/shop/src/otel_pg.rs`), and deleted `experimental/rizzdb-otel`,
`experimental/rizzdb-http`, and `crates/rizzdb-bench/src/otel_probe.rs`. Removed all
`experimental/*` dependencies from root `Cargo.toml` and `WORKSPACE_DAG`
(`tools/xtask/src/lint/deps_rules.rs`), locking zero root workspace dependencies on
`experimental/*` (which now retains only `experimental/rizzlang/`).

### 2026-12-27, IS-8z82

Added `zerocopy` (`0.8`, `default-features = false, features = ["derive"]`) to `rizzdb-index`'s
outgoing dependency allow-list (`INDEX_OUT` in `tools/xtask/src/lint/deps_rules.rs`) so `.seg`
container headers, footers, and block trailers decode via zero-copy, compile-time-sized layouts
(`ADR-0116`) alongside `.run` (`rizzdb-lsm`), WAL (`rizzdb-log`), and `pgwire` (`rizzdb-server`).

### 2026-12-27, IS-c47c

Added the Tier-1 pure `#![no_std]` (zero `alloc`) crate `crates/rizzdb-wire` (`rizzdb-wire -> {}`
in workspace DAG, depending solely on `zerocopy` with `default-features = false`) holding the
panic-free zero-copy binary wire decoders (`.run`, `.seg`, WAL headers/frames, `BloomView`) and
pure MVCC version-retention kernels (`ADR-0117`). Allowed `rizzdb-wire` as a normal dependency of
`rizzdb-log`, `rizzdb-lsm`, and `rizzdb-index` (updating `WORKSPACE_DAG` and `INDEX_OUT` in
`tools/xtask/src/lint/deps_rules.rs` and assigning `rizzdb-wire` to `storage` in
`tools/xtask/src/health.rs`).

### 2026-12-28, IS-ga3a

Extracted the derived-segment orchestration layer (`SegmentedIndexStore<F>`, `LiveSegmentIndex`,
`SegmentFamily`, `DerivedIndexStore`, `BlockCacheAdapter`, parallel/spilling base builds,
flush/merge/GC lifecycle, checkpoint staging, and `RecoveredSegMap` crash recovery) from
`crates/rizzdb-txn/src/seg_store/` into a dedicated workspace crate `crates/rizzdb-seg` sitting
directly below `rizzdb-txn`: `rizzdb-seg` depends on `rizzdb-sync`, `rizzdb-core`, `rizzdb-index`,
`rizzdb-log`, `rizzdb-lsm`, and `rizzdb-store` (dev: `rizzdb-seed`), and only `rizzdb-txn` depends
on `rizzdb-seg`. `rizzdb-txn/src/seg_store/` now retains only thin `EngineInner`/`Txn` glue
(`ExecutorBuildAdapter`, `BuildExecutor` dispatch, and `Txn` snapshot/overlay query helpers).
Updated `WORKSPACE_DAG`, lint crate scopes, `docs/internals/architecture.md`, and mapped
`rizzdb-seg` to the `seg-orch` subsystem in `tools/xtask/src/health.rs`.

### 2026-12-30, IS-vnvk

Extracted the pure scalar SQL function library (`SCALAR_FUNCTIONS`, `PURE_INFALLIBLE_SCALARS`,
`CATALOG_FUNCTIONS`, `eval_scalar`, array/JSON/string/math helpers) and the linear-time Thompson
NFA POSIX regex engine (`regex.rs`) from `crates/rizzdb-exec/src/{funcs/,regex.rs}` into a
standalone workspace crate `crates/rizzdb-funcs` depending solely on `rizzdb-core`. `rizzdb-exec`
depends on `rizzdb-funcs` and re-exports it as `pub use rizzdb_funcs as funcs;` so downstream
callers remain unchanged, while isolating the growing built-in library for parallel builds and
future pure expression-index evaluation below `rizzdb-exec`. Updated `WORKSPACE_DAG`, lint crate
scopes, `docs/internals/architecture.md`, and mapped `rizzdb-funcs` to `exec-core` in
`tools/xtask/src/health/mod.rs`.

### 2026-12-30, IS-tp5z

Allowed `rizzdb-index -> rizzdb-funcs` (in `WORKSPACE_DAG` and `INDEX_OUT` in
`tools/xtask/src/lint/deps_rules.rs`) and `rizzdb-store -> rizzdb-funcs` (in `WORKSPACE_DAG`,
used by `rizzdb-store`'s `RefIndex` reference oracle) so partial and expression ordered indexes
evaluate deterministic `IndexExpr` predicates and key expressions via `rizzdb-funcs::index_eval`
directly in Layer 0 without coupling storage or index maintenance to `rizzdb-sql` or `rizzdb-exec`
(`ADR-0131`). Updated `docs/internals/architecture.md` crate layering accordingly.
