# 0032. Filtered facet counts and bitmap selection in the planner

- **Status:** Proposed
- **Date:** 2026-11-18
- **Phase / spec:** phase-24-facets-v2
- **Related:** ADR 0008 (superset with recheck), ADR 0031 (facet indexes), ADR 0024
  (`multi_get`), ADR 0029 (ordered indexes and their planner rule)

## Context

`Txn::facet_counts` (`crates/nexdb-txn/src/txn.rs:762`, body `index.rs:2183`) counts one
index's values with no filter. A filtered facet query is emulated in the e-shop client
(`crates/nexdb-bench/src/eshop.rs:747`): one bitmap lookup on the more selective filter, the
rows' columns fetched, the other filters and the counts computed in the client, about 14 ms at
p50. The planner (`crates/nexdb-query/src/plan.rs:221`) uses the first bitmap index with an
equality conjunct, whatever its selectivity, and never intersects two. V3 (index against column
scan by selectivity) has been open since P0.

## Decision

1. **Disjunctive semantics.** A facet request has selections (AND across columns, OR of values
   within one) and counted columns. Each counted column's counts are taken under every
   selection except its own; `matched` is under all of them.
2. **One engine call** (`Txn::facet_counts_filtered`) on one table, over one or several bitmap
   indexes of it, at the transaction's snapshot with its writes overlaid.
3. **Exactness without fetching clean rows.** Let `X` be the write set's rows of the table plus
   the union of the dirty sets of every involved position. Rows outside `X` are counted from
   the bitmaps alone (intersections and cardinalities). Rows of `X` that the other selections'
   bitmaps admit for some counted column are read once (one projected `multi_get` at the
   snapshot, or the own image) and counted exactly. By ADR 0008's superset rule per position,
   no other row can count. Each index's root is captured once per request; roots of different
   indexes need not be the same commit's, because each covers the snapshot.
4. **Bitmap conditions in the planner.** Equalities and `OR`s of equalities on one bitmap column
   are exact conditions; ranges on a banded column give the overlapping bands as an inexact
   condition whose conjunct stays residual. Conditions on any number of columns and indexes of
   the table are intersected in one scan (`Scan::Bitmap`, replacing `Scan::Index`), with
   rechecks as decision 3.
5. **Selectivity rule.** The candidates' upper bound is the smallest condition's cardinality in
   the captured roots. Automatic selection takes the bitmap scan only if that bound is at most
   `BITMAP_MAX_FRACTION` of the table's rows, else a projection, table-columns or row scan.
   Primary-key and ordered-index rules keep priority and capture no bitmap root.
6. **Facet planning** (`nexdb_query::facets`): the bitmap path when every filter is
   bitmap-answerable; otherwise the bitmap candidates with the residual evaluated on fetched
   columns when within the fraction; otherwise a scan with every selection and the residual
   evaluated per batch. All paths give equal counts.

## Alternatives considered

- **Conjunctive counts only:** simpler, but a sidebar that offers "other colors" needs the
  disjunctive form, and conjunctive counts are a request with the selection moved to the
  residual.
- **Recheck every candidate:** what the emulation does; work proportional to the matched rows.
- **Capturing all indexes at one commit:** would need a cross-index publication point in the
  commit section; per-index coverage of the snapshot already gives exact results.
- **A cost model with statistics:** P3's planner; the bitmap cardinality bound is exact,
  available without statistics, and enough to answer V3.

## Consequences

- Facet counts cost container operations proportional to the counted values and the
  selections, plus reads of the dirty candidates, not of the matched rows.
- Plans on tables with bitmap indexes capture their roots at plan time, a fixed cost only when
  no key or ordered rule answers.
- `BITMAP_MAX_FRACTION` is a single constant; revisit with statistics in P3, and if the
  Phase 24 sweep shows the crossover depends on the storage.
