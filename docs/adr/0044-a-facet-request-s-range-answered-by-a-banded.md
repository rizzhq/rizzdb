# ADR-0044 — A facet request's range answered by a banded position

- **Status:** accepted
- **Created:** 2026-12-03
- **Amends:** [ADR-0032](0032-filtered-facet-counts-and-bitmap-selection.md), [ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md)
- **Amended by:** [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)
- **Related:** [ADR-0008](0008-bitmap-index-candidate-superset.md)

## Context

A facet request with a range conjunct (`price BETWEEN a AND b`) is answered by an ordered
index's entries or, past an eighth of a column table, by a filtered scan of the column. When the range holds a large share of the table, both read in
proportion to it: the demo's wide price range within a selected category needs the range over
the whole table (the category facet's counts are disjunctive), 480k of 1M rows, ~35 ms on a
laptop and ~90 ms on the deployed instance, against a storefront limit of 40 ms.

[ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md) introduced banded positions (fixed bounds, the position's value is the band) and
decided (decision 4) that a predicate on the raw column is never answered by a banded
position: bands answered only explicit band selections and counts. A binned bitmap index
with a candidate check (FastBit) answers a range by the bins it covers and checks the rows
of the two partly covered bins.

## Decision

1. **A range by bands.** In a facet request (`rizzdb_query::facets`, automatic path), the
   range conjuncts (`<`, `<=`, `>`, `>=`) on a column that a banded bitmap position holds
   become a bitmap condition on that position: the bands the range touches. A band whose
   bounds lie within the range is wholly inside; a band only partly inside (an *edge band*,
   at most two per range) is in the condition too, and its rows whose value lies outside the
   range are left out of the request (`FacetRequest::rows_not`). Those rows are found by
   reading the edge bands' rows (`try_facet_matched_rows`, exact) and their column values.
   Inside or partly inside is decided on the bounds alone, conservatively (a band that is
   wholly inside but not provably so is checked as an edge band).
2. **When not.** The conjuncts stay for the ordered index or the scan
   when the engine gives no set of the edge bands' rows (the transaction's own writes on the
   table, an index not covering the snapshot), when the edge bands hold more than half the
   table's rows (reading them by row would cost more than a scan of the column), or when the
   range touches no band. A forced path is unchanged.
3. **Exactness.** The condition is exact as any bitmap condition is ([ADR-0008](0008-bitmap-index-candidate-superset.md): rows changed
   since the capture are rechecked by value), and the left-out rows are read at the request's
   snapshot, so every path answers alike (invariant 1).
4. **SQL.** `CREATE INDEX … USING BITMAP (col BANDS (b1, b2, …), …)` declares a banded
   position: literals of the column's type, strictly ascending, 1 to 255 ([ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md) decision
   3's rules, `Bands::new`). `BANDS` on another kind of index is refused.

## Alternatives considered

- **Faster column scans only:** the scan of a range over a large share of a 1M-row column
  stays proportional to the table; earlier work took it from ~50 to ~35 ms, not below the limit.
- **Bit-sliced or range-encoded indexes** ([ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md)'s alternative): any range without fixed
  bounds, but a new index kind; bands exist, and a storefront's price filter moves in fixed
  steps, so the edge bands are small or absent.
- **The inside bands' rows as a set** (`rows`) instead of a condition: the same answer with
  an extra set of up to the whole table built per request; as a condition the engine
  intersects it with the other conditions it already captures.

## Consequences

- A range over a banded column costs bitmap work and the edge bands' rows, not the range's
  rows: the demo's wide range 35 → 16 ms on a laptop.
- Bands are a schema choice: their bounds decide which ranges are exact without a check.
  A range across fine bands touches many bands (up to 256 bitmaps OR-ed per counted set).
- Own writes on the table keep the previous paths for such a request.

## Amendments

### 2026-12-04

Decision 1: the edge bands' rows read are those the request's exact (equality) conditions on
other columns keep; only they can match the request.

### 2026-12-04

Decision 1: when an ordered index leading with the banded column is readable, the edge rows
outside the range are the edge rows less that index's entries in the edge bands' parts of the
range, with no row read; otherwise they are read by row as decided. Decision 2's half-table
limit is unchanged.

### 2026-12-15 — [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

Adds hierarchical roaring-bitmap level-trees (`LEVEL_FANOUT = 4`) on `.seg` base segments so contiguous band ranges evaluate in `O(log N)`.
