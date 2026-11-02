# 0013. Authority interface and per-table storage

- **Status:** Proposed
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 sections 8.1, 8.3)
- **Related:** supersedes ADR 0001; ADR 0002, 0005, 0012; README invariants 1, 3, 4, 5

## Context

ADR 0001 made an in-memory row map the only authoritative representation for P0. P1 needs data
larger than memory and, by the P0 review (decision 6), column-primary tables. Commit
validation, representation builds, checkpoints, recovery and the query fallback all name the
P0 row store directly (RFC 0001, review question 6).

## Decision

- Every table has exactly one **authority**, chosen at `CREATE TABLE` with
  `storage = 'row' | 'columnar'` (default `row`). One partition per table in P1.
- The authority implements one trait (RFC 0001 section 8.1): coverage `[lower,
  applied_through]` with `lower <= ` version horizon; `key_owner(ts, key)` for uniqueness checks
  outside the commit section; `next_sequence`; an infallible synchronous `apply` inside the
  commit section; `scan`, `fetch`, `get_by_key` at any covered snapshot; durability as a
  manifest component (`checkpoint`, `recover`, `replay_from`); incremental `prune`. All methods
  take `&self`; implementations synchronize internally.
- Everything that names the P0 row store goes through the trait: representation builds read
  `Authority::scan`; the automatic query fallback on `NotCovered` goes to the authority.
- Commit conflict checks do **not** go through the authority (ADR 0017).
- A **reference implementation** (the P0 version map behind the trait) stays in the codebase;
  an engine configuration runs on references only; row- and column-primary authorities are
  tested against it and against each other (P0 review decision 7).

## Alternatives considered

- **Keep the row store as the only authority** and columns always derived: rejected by the P0
  review (decision 6).
- **Column-primary later behind a generic interface:** lower risk; the user chose
  column-primary as a P1 goal.

## Consequences

- Two authority implementations share one test suite and the crash loop.
- The P0 row store becomes the reference implementation, not production code.
- Multiple partitions per table (and cross-partition key uniqueness) are deferred.
