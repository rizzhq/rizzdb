---
id: ADR-0039
title: "Owned sessions and the engine's close"
status: accepted
created: 2026-11-22
note: "(Phase 26b); superseded in part: `Session::read_at`, `Session::sync` and `sealed` were cut"
---

# ADR-0039 — Owned sessions and the engine's close

- **Status:** Accepted (2026-11-22, with the Phase 26 spec; revised after the Phase 26 spec's review rounds 1–3, 2026-11-22)
- **Audit (2026-11-26):** Superseded in part: `Session::read_at`, `Session::sync` and the `sealed` flag were cut (P2 decision log rows 41, 60). The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Date:** 2026-11-22
- **Phase / spec:** [phase-26-operations-base](../archive/phases/phase-26-operations-base.md) (Phase 26b)
- **Related:** ADR-0003 (single commit sequencer), ADR-0017 (pin age limits), ADR-0019 (lock
  hold), ADR-0023 (sealing the WAL on close), ADR-0038 (the lock's lifetime); README invariants 2
  and 3; architecture review P11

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
     work (ADR-0019) or one checkpoint.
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
4. **The directory lock (ADR-0038) belongs to `EngineInner`** and is released when the last
   `Arc` drops, that is, after the last session and transaction. Another process cannot open the
   directory while a stale transaction still reads its files.
5. **Pins of owned transactions** follow ADR-0017's age limits unchanged.

## Alternatives considered

- **A separate `OwnedTxn` type.** It would duplicate the transaction's code (≈ 2 100 lines) and
  every `Reader` implementation.
- **A generic handle parameter** (`Txn<H: Deref<Target = EngineInner>>`). It is zero-cost, but it
  changes the 85 `Txn<'…>` sites outside `txn.rs` and every signature that names a transaction.
- **Keep the engine alive until the last session** (no close on `Engine::drop`). Dropping the
  handle would then no longer close the database, and tasks would need strong references.
- **Close waits for sessions to end.** A forgotten transaction would hang the close.

## Consequences

- A server (P3) can hold owned transactions per connection, and tests can move them between
  threads.
- Each access to the engine through a transaction pays one enum branch. The commit p50 gate
  checks it.
- `BatchStream<'t>` still borrows its transaction. An owned stream is P3 server work.
- A loom model of commit against close, in a `*_loom` module, joins the definition of done.
  A stress test covers a committer stalled at the close.

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- **Cut:** `Session` offers only `begin`, `begin_read_only` and `is_closed`; `read_at` and `sync` (decision 2) do not exist (P2 decision log rows 41, 60; they return with the server in P4 Phase 37).
- **Cut:** `CloseState` has `closed` and `gate` only; there is no `sealed` flag (decision 3).
- Close runs only in `Drop` and discards a seal error; a fallible `Engine::close` is a P3 Phase 30b item.
- Still holds: `EngineRef`, `OwnedTxn`, the storage-gate close barrier.
