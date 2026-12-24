---
id: ADR-0031
title: "Bitmap indexes: a row becomes dirty only when its indexed value changes"
status: accepted
created: 2026-11-18
amended-by: [ADR-0033, ADR-0041]
note: "(Phase 24); (Phase 29c: the writer in `rizzdb-index`)"
---

# ADR-0031 — Bitmap indexes: a row becomes dirty only when its indexed value changes

- **Status:** Accepted (Phase 24, 2026-11-18, after two review rounds of the spec)
- **Audit (2026-11-26):** Amended by ADR-0033. The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Date:** 2026-11-18
- **Phase / spec:** phase-24-facets-v2
- **Related:** ADR-0008 (bitmap index as candidate superset with recheck), ADR-0016
  (synchronous maintenance), ADR-0027 (patches); Phase 24b (multi-column indexes and bands,
  which extend this rule per column and to bands)

## Context

A bitmap index's writer (`crates/rizzdb-txn/src/index.rs:463`) runs in the commit section. It
puts a row into the dirty set D on every put or delete of the table, or on a patch that names
the indexed column (`affected_by`, `index.rs:927`, Phase 22). Rows of D are rechecked against
the authority at read time, and the prune removes them later.

A put that keeps the indexed value still makes the row dirty: the e-shop's `price_stock` patches
`price` and `price_band` together (`crates/rizzdb-bench/src/eshop.rs:719–722`), and about a
quarter of its new prices keep the band, so those rows are rechecked by every facet query until
pruned. The P2 plan asks that an index become dirty only when an indexed value changes, folding
Phase 22's patch rule into the comparison.

## Decision

1. **The rule.** For each mutation of the indexed table: a patch that does not name the column
   is unchanged (no image read). Otherwise, if the row is outside D and its known latest code
   equals the code of the after-image's value (`IndexShared::default` for a short row), the
   writer skips the mutation: no bit, no D entry, no move in D's timestamp order, no
   `dirty_inserts`. A row already in D is applied as before. A delete or an insert always
   changes.
2. **Why it is exact.** Outside D the row's bit is exactly its latest value at every covered
   snapshot (ADR-0008 as amended in Phase 7c). A version with the same value keeps that true
   below and above its timestamp, so the row may stay outside D. A row in D keeps today's
   handling, so the prune's keep-set rules are unchanged.
3. **Loaded writers.** A writer loaded from an index file replays without touching D
   (`replay_exact`) and holds unresolved latest values until its settle; the rule does not
   apply there, and an unresolved value never equals. After the settle D is empty and every
   bit exact, which is the rule's premise.

## Alternatives considered

- **Keep the patch-name rule only:** full-row updates and patches that keep the value stay
  dirty; the plan asks for the comparison.
- **Compare in `prepare`, outside the section:** the writer's latest-value table is the
  writer's state; reading it outside the section would need a second synchronization, for a
  saving of one table lookup per put.
- **Skip also for rows in D:** possible when the newest dirty code equals the new one, but it
  would interact with the prune's `dirty_since` rule (a prune must not drop a code a newer
  version holds), for little gain.

## Consequences

- Puts that keep a facet value cost the writer one code lookup and no path copy; fewer rows
  are rechecked by facet reads.
- The rule is per indexed column, so Phase 24b's multi-column indexes apply it per position,
  and bands compare band numbers.
- Revisit if a row in D with a same-value put becomes common enough to matter (alternative 3).

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- The dirty rule and the patch-name rule apply per index position, not per index, and a banded position compares band numbers, not values (ADR-0033 decision 6).

### 2026-11-27, Phase 29b

- `rizzdb-txn`'s `index.rs` is split by ownership: the bitmap index's writer (the Context's `crates/rizzdb-txn/src/index.rs:463`) is `IndexWriter` in `crates/rizzdb-txn/src/index/writer.rs`, unchanged; the Context's `affected_by` (`index.rs:927`) had no function of that name before the split either, and the Phase 22 patch rule it describes is `IndexWriter::names_column` in the same file ([Phase 29b spec](../archive/phases/phase-29b-crate-boundaries.md), M6).

### 2026-11-29, Phase 29c I3

The bitmap index's writer (the Context's `crates/rizzdb-txn/src/index.rs:463`) is
`rizzdb_index::writer::IndexWriter` (`crates/rizzdb-index/src/writer.rs`) since Phase 29c's I3,
unchanged; the dirty-on-change rule is `IndexWriter::unchanged` and the Phase 22 patch rule
(the Context's `affected_by`, `index.rs:927`) `IndexWriter::names_column`, in the same file
([Phase 29c spec](../archive/phases/phase-29c-index-crate.md); this amendment cites symbols instead of
line numbers, ADR-0041's header).
