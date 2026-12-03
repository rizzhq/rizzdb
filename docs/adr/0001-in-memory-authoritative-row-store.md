---
id: ADR-0001
title: "In-memory authoritative row store for P0"
status: superseded
created: 2026-10-31
superseded-by: [ADR-0013]
---

# ADR-0001 — In-memory authoritative row store for P0

- **Status:** Superseded by ADR-0013 (2026-11-02)
- **Audit (2026-11-26):** checked against the code and later ADRs: superseded by ADR-0013 (header already says so); the P0 map survives only as the reference authority and test oracle.
- **Date:** 2026-10-31
- **Phase / spec:** phase-1 (accepted at the latest in the Phase 1 design step)
- **Related:** ADR-0002, ADR-0003, README invariants 3 and 4, README open question 1

## Context

Every partition needs one unambiguous authoritative representation from which all other
representations can be rebuilt and against which recovery is defined. The README leaves
"B+tree versus LSM" open. P0 is a storage *correctness* experiment: its risk lies in
visibility, publication, delta merge and recovery semantics, not in page management.
Building a paged B+tree or an LSM first would push those questions back by weeks and blur
which layer causes a failure.

## Decision

For P0 the authoritative state of each table is an **in-memory ordered map
`RowId -> VersionChain`**, where a version chain is a list of `(commit_ts, Option<Row>)`
ordered newest-first (`None` = tombstone). Durability comes from the logical WAL
(ADR-0002) plus periodic full checkpoints of the latest committed state.

The row store sits behind a `RowRepresentation` trait (`get`, ordered `scan`, `apply`)
narrow enough that a paged implementation can replace it without changing the transaction
or query layers.

## Alternatives considered

- **Paged B+tree on disk:** realistic, but much more code (buffer pool, splits, page
  logging) before any visibility question can be tested.
- **LSM tree:** natural fit for MVCC keys, but compaction, levels and bloom filters are a
  second large subsystem. Also premature.
- **Embed an existing KV store (RocksDB, sled, fjall):** fast to start, but hides the
  recovery and publication behavior we want to own and test.

## Consequences

- Data must fit in memory. This is acceptable for the 1M-row experiment.
- Recovery time grows with checkpoint size, which is acceptable for P0.
- The trait boundary must not leak in-memory assumptions (for example, returning references
  into the map). Reviews must check this.
- Revisit before P1 or before any larger-than-memory workload. The B+tree versus LSM
  question stays open.
