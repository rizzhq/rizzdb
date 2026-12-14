---
id: ADR-0063
title: "Generic SidecarIndexStore lifecycle for engine-managed secondary indexes"
status: accepted
created: 2026-12-14
issues: [ISS-k7nq]
---

# ADR-0063 — Generic SidecarIndexStore lifecycle for engine-managed secondary indexes

## Context

Engine-managed sidecar indexes (`FtsStore` per `ADR-0046` and `JsonBitmapStore` per `ADR-0049`) previously duplicated the same concurrency and durability machinery across ~1,400 lines in `crates/rizzdb-txn/src/fts.rs` and `crates/rizzdb-txn/src/json_bitmap.rs`: `persist_lock` + atomic `apply_commit` against torn reads, budgeted `build_buffer` during online `CREATE INDEX`, `persist_buffer` + rebase + overflow fallback during streaming disk persistence, `scan_fallback` on budget breach or fault, `checkpoint_volume_due` accounting, and `remove_index`/close cleanup. Independent boolean and `Option` flags allowed contradictory states and caused mirror-image defects across both stores.

## Decision

Extract a single generic `SidecarIndexStore<I: SidecarIndex>` and `LiveSidecar<I>` in `crates/rizzdb-txn/src/sidecar.rs` owning the entire lifecycle through a mutually exclusive `SidecarPhase<Op>` state machine:

```text
Building --(finish_build + replay)--> Live <--(persist_one + rebase)--> Persisting
   |                                   |                                    |
   +--(buffer overflow / build err)----+--(resident cap / persist overflow)-+
   v                                   v
Fallback ------------------------------+--(remove_index)--> Closed
```

- **Narrow `SidecarIndex` trait:** Domain stores (`FtsIndex`, `JsonBitmapIndex`) supply only column touch checks, op extraction/replay, live mutation application, byte estimation, streaming serialization (`write_with_ts`), and optional lazy disk reopen (`reopen_persisted`).
- **Atomic commit application & lock order:** `apply_commit` acquires `write(&live.inner)` at most once per affected index per commit, preventing torn half-applied commits during concurrent `persist_one`. Strict lock order (`persist_lock -> inner`, `by_index / by_table -> inner`, with `remove_index` dropping map locks before `inner` and never taking `persist_lock`) guarantees deadlock freedom.
- **Durability & drop-race safety:** `persist_one` transitions `Live -> Persisting` under a brief write lock, ensures WAL durability up to `max(through_ts, snap_ts)` via `make_durable`, writes atomically via `.tmp` + `sync` + `rename` + `sync_dir`, and pairs `SeqCst` `dropped` checks with `SidecarPhase::Closed` so `remove_index` never leaves an orphan file or resurrects a closed/fallback sidecar on persist completion or unwind.
- **Bounded memory & checkpoint volume:** `SidecarBudget` caps `Building`/`Persisting` buffers (`max_buffer_bytes`), per-index internal memory (`max_index_bytes`), and optional hard resident ceilings (`max_resident_bytes`, transitioning cleanly to `Fallback` on breach). `checkpoint_volume_due` centralizes dirty-delta checkpoint triggering.
- **Verification:** Exhaustive `loom` models verify `persist_one` rebase, `Building` replay, and concurrent `remove_index` directly on `SidecarIndexStore`, complemented by `shuttle` engine tests.

## Alternatives considered

- **Per-run LSM-coupled secondary indexes (ClickHouse MergeTree skipping/inverted indexes):** Embedding sidecar data inside every immutable LSM run eliminates separate sidecar persistence and MVCC overlays, because run visibility automatically matches table snapshots. However, point/top-K BM25 (`ADR-0046`) and dynamic JSON path roaring-bitmap intersections (`ADR-0049`) benefit from a single merged vocabulary/bitmap per table without per-run fan-out and global IDF/doc-length reconciliation across L0–Ln runs, and would require invasive compaction rewriting for every new sidecar index type. Revisit only if multi-hundred-GB tables make single-sidecar rebuild/compaction latency prohibitive.
- **Keep separate stores with shared helper functions:** Leaving independent `LiveFtsState` / `LiveJsonBitmapState` structs with shared utility functions would still allow phase/flag drift and duplicate concurrency fixes.

## Consequences

- `FtsStore` and `JsonBitmapStore` become zero-overhead type aliases over `SidecarIndexStore<FtsIndex>` and `SidecarIndexStore<JsonBitmapIndex>`, removing ~1,000 lines of duplicated concurrency code.
- Any future engine-managed sidecar index (e.g. vector or trigram indexes) plugs directly into `SidecarIndex` and automatically inherits Loom-verified buffering, persistence, memory fallback, orphan sweeping, and transactional DDL coordination.
- Single-file sidecars remain coupled to exact `persisted_ts == visible_ts` on reopen (rebuilding from the table on crash mismatch); if table sizes outgrow single-file rebuilds, incremental multi-segment sidecars can be introduced behind the same `SidecarIndexStore` boundary.

