# ADR-0039 — Owned sessions and the engine's close

- **Status:** accepted
- **Created:** 2026-11-22
- **Amends:** [ADR-0003](0003-single-commit-sequencer.md), [ADR-0023](0023-group-commit-and-watermarks.md)
- **Amended by:** [ADR-0042](0042-maintenance-driver.md), [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md), [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md), [ADR-0112](0112-pull-based-resumable-portals-and-embedded-facade.md)
- **Related:** [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0019](0019-lock-hold-invariant.md), [ADR-0038](0038-vfs-directory-lock-and-export.md)

## Context

`Txn<'e>` holds `&'e EngineInner` (`crates/rizzdb-txn/src/txn.rs:88-89`), and `Engine::begin`
returns `Txn<'_>` (`accessors.rs:168-203`). A transaction cannot outlive a borrow of the
`Engine`, so it cannot be stored in a connection object, moved to a spawned thread, or held
across calls of a server. The rest of the transaction state is already owned: the snapshot pin
holds `Arc`s (`registry.rs:203-210`), and so does the catalog snapshot.

`Engine` wraps `Arc<EngineInner>`. Its `Drop` stops the tasks and seals the WAL
(`lib.rs:256-262`, `maintenance.rs:196-213`, `lib.rs:761-768`). Background tasks hold a
`Weak<EngineInner>` (`lib.rs:286-296`).

## Decision

1. **`Txn<'e>` holds an `EngineRef<'e>`**, either `Borrowed(&'e EngineInner)` or
   `Shared(Arc<EngineInner>)`, which dereferences to `EngineInner`. `Engine::begin` and the
   borrowed API are unchanged. `OwnedTxn = Txn<'static>`.
2. **`Session`** (`Clone + Send + Sync + 'static`, from `Engine::session()`) holds
   `Arc<EngineInner>`. It offers `begin`, `begin_read_only`, `read_at`, `sync` and `is_closed`.
   DDL and maintenance stay on `Engine`.
3. **Close.** `Engine::drop` sets `closed`, takes a **storage gate** exclusively and releases it
   at once (a barrier), then stops the tasks and seals the WAL inside the commit section, as
   today, and then sets `sealed`.
   - **The gate** is a reader-writer lock at rank 0. Its shared side is taken only at outermost
     entry points: task steps, a committer's help, and the public maintenance and checkpoint
     calls. A thread-local flag lets nested entry points skip it, since a nested read lock behind
     a waiting writer would deadlock. It is never taken while an engine lock is held.
   - An entry point acquires the shared side only after reading `closed` as false, and re-reads
     it once acquired. So a step in flight at the close finishes before the barrier passes, and
     one acquiring after it leaves. The close is not starved, and it waits at most one step's
     work ([ADR-0019](0019-lock-hold-invariant.md)) or one checkpoint.
   - **Holding the exclusive side across `stop_tasks` would deadlock.** A task blocked on the
     shared side behind the writer would be joined by `stop_tasks`, hence the barrier.
   - A committer reads `closed` inside the commit section before it is assigned a timestamp. If
     it is set, the commit returns `Error::Closed` and appends nothing. The section orders the
     check against the seal, so no frame follows the seal.
   - **No storage work after the close.** A committer also reads `closed` at `commit()` entry and
     in the write-stall loop before each wait and help step, so a stalled committer neither
     flushes, nor compacts, nor checkpoints after the tasks stopped. Storage and checkpoint
     steps and `maintain()` check it first.
   - Waits for work only a task would finish (the coverage wait and `wait_index_ready`) return
     `Closed` instead of running to their deadline.
   - `Session::begin*` returns `Closed` after the close.
   - `Session::sync` returns `Ok(durable_ts)` without syncing only once `sealed` is set, and syncs
     normally before that. It returns `Poisoned` if the seal failed.
   - `EngineInner::sync` and the flush's durable hook never short-circuit, so a flush in flight
     during the close still makes its data durable before it installs.
   - A live transaction's reads keep working until it drops; no task runs any more, and nothing
     deletes files.
4. **The directory lock ([ADR-0038](0038-vfs-directory-lock-and-export.md)) belongs to `EngineInner`** and is released when the last
   `Arc` drops, that is, after the last session and transaction. Another process cannot open the
   directory while a stale transaction still reads its files.
5. **Pins of owned transactions** follow [ADR-0017](0017-conflict-table-and-two-horizons.md)'s age limits unchanged.

## Alternatives considered

- **A separate `OwnedTxn` type.** It would duplicate the transaction's code (≈ 2 100 lines) and
  every `Reader` implementation.
- **A generic handle parameter** (`Txn<H: Deref<Target = EngineInner>>`). It is zero-cost, but it
  changes the 85 `Txn<'…>` sites outside `txn.rs` and every signature that names a transaction.
- **Keep the engine alive until the last session** (no close on `Engine::drop`). Dropping the
  handle would then no longer close the database, and tasks would need strong references.
- **Close waits for sessions to end.** A forgotten transaction would hang the close.

## Consequences

- A multi-connection server can hold owned transactions per connection, and tests can move them between
  threads.
- Each access to the engine through a transaction pays one enum branch. The commit p50 gate
  checks it.
- `BatchStream<'t>` still borrows its transaction; owned streaming cursors are left to server portal execution.
- A loom model of commit against close, in a `*_loom` module, joins the definition of done.
  A stress test covers a committer stalled at the close.

## Amendments

### 2026-11-26

Changes from the initial decision:

- **Cut:** `Session` offers only `begin`, `begin_read_only` and `is_closed`; `read_at` and `sync` (decision 2) do not exist.
- **Cut:** `CloseState` has `closed` and `gate` only; there is no `sealed` flag (decision 3).
- Close runs only in `Drop` and discards a seal error; a fallible `Engine::close` is a future item.
- Still holds: `EngineRef`, `OwnedTxn`, the storage-gate close barrier.

### 2026-11-28 — [ADR-0042](0042-maintenance-driver.md)

Adds explicit fallible `Engine::close(self) -> Result<()>` joining background maintenance workers and surfacing WAL seal errors.

### 2026-12-13 — [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md)

Enforces `CloseState` and `poisoned` checks uniformly inside `CommitFence` entry constructors.

### 2026-12-23 — [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md)

Registers post-commit background derived-index base builds with `CloseState::enter()` and polls `is_closed()` per scan chunk.

### 2026-12-23 — [ADR-0112](0112-pull-based-resumable-portals-and-embedded-facade.md)

Restores `Session::read_at(ts) -> Result<OwnedTxn>` so resumable `StreamingPortal`s read an owned `'static` snapshot at the active transaction's timestamp.
