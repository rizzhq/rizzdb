---
id: ADR-0035
title: "Resident column projections retired: column-primary tables and secondary indexes instead"
status: accepted
created: 2026-11-19
amended-by: [ADR-0041]
note: "(Phase 25b); amended in Phase 29a (another format is `UnsupportedFormat`); amended in Phase 29b (`rizzdb-column` is `rizzdb_lsm::memtable`); (Phase 29c)"
---

# ADR-0035 — Resident column projections retired: column-primary tables and secondary indexes instead

- **Status:** Accepted (2026-11-22, at Phase 25b's close, decision log row 40); revised after review round 1, 2026-11-19; decided at Phase 25a's close by exit 5's D4 precondition
- **Audit (2026-11-26):** Amended (wording only). The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Amended:** 2026-11-26, Phase 29a: databases that could hold a projection are refused with
  `Error::UnsupportedFormat { file, kind, found, expected }` ([Amendments](#2026-11-26-phase-29a)).
- **Amended:** 2026-11-26, Phase 29b: decision 3's crate `rizzdb-column` is folded into `rizzdb-lsm`
  as `rizzdb_lsm::memtable`; the oracle is behind `rizzdb-lsm`'s `testing` feature
  ([Amendments](#2026-11-26-phase-29b)).
- **Date:** 2026-11-19
- **Phase / spec:** [phase-25-column-format-v2-and-projections-retired](../archive/phases/phase-25-column-format-v2-and-projections-retired.md) (Part B, Phase 25b)
- **Related:** P2 plan decision D4 (the user, 2026-11-14) and D2 (no compatibility); supersedes
  ADR-0007 on acceptance; amends ADR-0016, ADR-0022, ADR-0030 and ADR-0032; ADR-0015, ADR-0029, ADR-0034; README
  invariants 1, 5 and 7; architecture review P4

## Context

A projection (ADR-0007, persisted by ADR-0022) is a resident column copy of some columns of a
row-primary table. It consists of an in-memory segment at `T0` and the synchronous delta log of
newer versions (ADR-0016). Compactions and rewrites swap generations, and every checkpoint
writes the whole segment again (`<id>.seg`). The P2 architecture review (P4) found two column
stacks with two encodings, two zone-map implementations and two scan paths. It found 145 bytes
of memory per row, and whole-segment rewrites at checkpoints that cause the 58 × write
amplification at 100 commits/s (P2 exit criterion 6).

The user's decision D4 (`docs/p2-plan.md`, "Decisions") reads: "**D4 — resident
projections:** retired if the Phase 18 and Phase 25 measurements support it."

- **Phase 18's part.** Its workloads were the e-shop, the analytics comparison, `commit-disk`,
  `latency` and `lsm-reads`. None of them reads a projection: the analytics comparison reads a
  column-primary table, and the e-shop creates no projection.
- **The one measured use** is Phase 24's `facet-sel` table "row with a projection" (reported,
  not gated). There a bitmap scan fetches rows from the projection, not from the row store.
- **Phase 25's part** is Phase 25a's measurement (its spec, exit 5). It runs the column-primary
  table on the same sweep with column run format 2 (ADR-0034), next to the projection table.

The LSM memtable is the delta log over an empty segment (ADR-0014 amendment 2). It must stay.

## Decision

0. **Precondition (D4).** This decision takes effect only if Phase 25a's post measurement
   supports it. In the medians of `p25-post-1..3`, the column-primary table's forced bitmap
   lookup p50 must be at most 3 × the row-with-projection table's forced bitmap lookup p50 at
   the 0.1 %, 1 % and 3 % points of `facet-sel`. If the condition is missed, Phase 25b does not
   start, and the retirement goes back to the user with the figures. The ADR then stays
   `Proposed`.
1. **Projections are removed from the engine.** That covers `create_projection` and
   `drop_projection`, `ProjectionDef` and `ProjectionId`, the catalog changes `CreateProjection`
   and `DropProjection`, the projection writer and its generation swaps (compaction, rewrite),
   persistence (`.seg` files, `FileKind::Segment`, the manifest's projection key), recovery's
   loaded segments, the planner's `Scan::Column` and `AccessPath::Column`, the bitmap scan's
   "fetch from a covering projection" source, and the projection statistics and accessors.
2. **The replacement is the table's storage plus secondary indexes.** A table that needs
   columnar scans is created column-primary (ADR-0015, with ADR-0034's format). A table that needs
   ordered or selective access gets ordered (ADR-0029) or bitmap (ADR-0031–ADR-0033) indexes. Choosing
   a table's storage at creation stays the only way to get a column layout. Converting a table's
   storage is not provided (ADR-0014 amendment 10 deferred it; it stays deferred).
3. **What stays in `rizzdb-column`:** the chunked delta log and its writer, roots, runs, arenas and
   `RowSet` (the memtable of every LSM table), the `SetOnce` cell, and the P0 delta store as the
   delta log's test oracle. The segment shrinks to the schema the log needs (column types). Segment
   blocks, their encodings and zone maps, `SegmentBuilder`, the merge-on-read with segment rows,
   generation builds and segment files are deleted. After this, run format 2 (ADR-0034) is the
   one at-rest column encoding, written by both the memtable flush and compaction.
4. **What stays in the maintenance framework:** the synchronous apply step, its failure semantics
   and the lifecycle handover (ADR-0016) remain for bitmap indexes, which are their only
   synchronous representation from now on. Generation swaps (ADR-0016 amendment 3) are deleted
   with their only user.
5. **Format.** The catalog changes `CreateProjection` (tag 1) and `DropProjection` (tag 7) and the
   manifest's projection key are no longer valid. The spec's format generation (Part B) bumps the
   manifest and the record payload format (the WAL segment layout does not change, so its
   format number stays), so that a database that could
   hold a projection is refused at open with `Unsupported`, and nothing is deleted (D2: no
   migration). A `.seg` file name is no longer recognized as an id-named file, so no process
   deletes or reads one.
6. **The planner.** With no projections, the bitmap scan's fetch source is the table's store.
   The selectivity fractions keep their keys, row store 0.7 and column-primary store (Phase 25a's
   value), minus the projection case of ADR-0032 decision 5.

## Alternatives considered

- **Keep projections and persist them incrementally** (the paging that Phase 14 deferred). That
  would mean a second column store with its own compaction, its own checkpoint rules and its own
  format next to ADR-0034's runs. This is the problem P4 names.
- **Re-implement projections as a second LSM row tree in format 2** (a covering column copy kept
  by the table's LSM). That is possible later as a covering index (ADR-0029 excluded covering
  columns). No P2 workload needs it, and decision 0 makes the retirement depend on
  column-primary tables meeting the facet-sel evidence.
- **Keep the code and stop creating projections.** It would leave the dead weight in every
  recovery path, the crash loop and the differentials, and keep the two encodings P4 names.

## Consequences

- One column stack: run format 2 for data at rest, the delta log in memory. The e-shop and the
  analytics workload are unchanged.
- The model differentials and the crash loop lose the projection access path. Snapshot
  equivalence (README invariant 1) is still checked across row, column-primary, bitmap and
  ordered-index access paths on three storages.
- A row-primary table can no longer get a column copy. A user who wants both fast point updates
  and fast scans of a table chooses column-primary (writes cost a row-tree put per change in
  either storage), or waits for a covering index in P3.
- Checkpoints no longer rewrite segment files. That removes the cause of P1's write-amplification
  figure that the architecture review names. Phase 26's change-driven checkpoints remain the rest
  of P2 exit criterion 6.
- On acceptance: ADR-0007 becomes `Superseded by ADR-0035`. ADR-0016 gets an amendment note
  (generation swaps deleted; synchronous representations are bitmap indexes). ADR-0022 gets one
  (the projection component is deleted; the index component stays). ADR-0030 gets one
  (`drop_projection` is deleted with the kind). ADR-0032 gets one (decision 5: no projection
  fetch source).

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- Decision 0's precondition was missed on runs `p25-post-1/2` and met on `p25-post-5` after the user-chosen change A10c, not on the medians of `p25-post-1..3` (P2 decision log rows 33(a), 34(c)).
- Decision 6's "Phase 25a's value" is 0.35.
- This ADR amends ADR-0016, ADR-0022, ADR-0030 and ADR-0032 and supersedes ADR-0007; those now say so in their headers.

### 2026-11-26, Phase 29a

Decision 5's "refused at open with `Unsupported`" no longer holds: a manifest or record payload
of an older format is refused with `Error::UnsupportedFormat { file, kind, found, expected }`,
and nothing is deleted ([Phase 29a spec](../archive/phases/phase-29a-deletion.md), "Format check"; see
ADR-0036 and ADR-0018).

### 2026-11-26, Phase 29b

Decision 3's "What stays in `rizzdb-column`" now reads "what stays in `rizzdb_lsm::memtable`": the
crate `rizzdb-column` is folded into `rizzdb-lsm` as the module `memtable`
(`crates/rizzdb-lsm/src/memtable/`), unchanged ([Phase 29b spec](../archive/phases/phase-29b-crate-boundaries.md),
M1). The delta log, its writer, roots, runs, arenas, `RowSet` and `SetOnce` are there; the P0 delta
store, the delta log's test oracle (`memtable::oracle`, the gated `mod delta`), is compiled only
with `rizzdb-lsm`'s `testing` feature, which `rizzdb-txn`'s `testing` enables.

### 2026-11-28, Phase 29c

Decision 4's framework, which kept its writers as trait objects that never named a
representation type, now names the bitmap index writer in one place: a provided,
`#[doc(hidden)]` method `SyncWriter::index_writer` (`None` for every other writer) replaces the
downcast `as_any_mut`, for the prune install step and the engine's gated test support ([Phase
29c spec](../archive/phases/phase-29c-index-crate.md), cut B8; ADR-0041 decision 3). Bitmap indexes stay
the framework's only synchronous representation; the framework and the index writer move
together to `rizzdb-index` (ADR-0041), so the trait naming the writer creates no dependency
between crates.

### 2026-11-29, Phase 29c I3

In the commit that moves it (Phase 29c item 7, I3): decision 4's framework and the bitmap
index writer it names (`SyncWriter::index_writer`) are both in `rizzdb-index`
(`rizzdb_index::sync_rep`, `rizzdb_index::writer`), as the amendment of 2026-11-28 expected.
