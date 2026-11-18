# 0031. Facet indexes: several columns, numeric bands, and dirty only on change

- **Status:** Proposed
- **Date:** 2026-11-18
- **Phase / spec:** phase-24-facets-v2
- **Related:** ADR 0008 (bitmap index as candidate superset with recheck), ADR 0016
  (synchronous maintenance), ADR 0022 (persisted index files), ADR 0026 (type dispatch), ADR
  0027 (patches); README invariants on snapshot reads

## Context

A bitmap index today covers one NOT NULL column (`IndexKind::Bitmap { column }`,
`crates/nexdb-core/src/schema.rs:422`). Its writer (`crates/nexdb-txn/src/index.rs:463`) runs in
the commit section and puts a row into the dirty set D on every put or delete of the table, or
on a patch that names the column (`affected_by`, `index.rs:927`, Phase 22). Rows of D are
rechecked against the authority at read time.

The e-shop (P2 exit criterion 3) needs facets over six product columns, a price-range facet
and an "in stock" facet. It maintains a `price_band` column in the client
(`crates/nexdb-bench/src/eshop.rs:292`) and has six indexes, so each product commit runs six
writers. Every price change makes its row dirty in the price-band index even when the band
does not change, and an "in stock" facet indexed on `stock` would make every checkout's stock
decrement dirty although the row stays in stock.

## Decision

1. **A bitmap index covers 1–16 distinct live NOT NULL columns of an index type** of one table:
   `IndexKind::Bitmap { columns: Vec<BitmapColumn> }`. Each position has its own value
   bitmaps, its own dirty set `D_p` with its timestamp order, and its own latest-value table and
   codes. All positions live in one root, published by one `Arc` swap per commit, and one
   writer applies a commit to all of them. ADR 0008's rules (superset; a row outside `D_p` has
   exactly the bit of its visible value in `p`) hold per position. The single-column form is the
   one-position case, and its reads (`index_lookup`, `index_scan`, `facet_counts`) keep their
   contract; they refuse other forms.
2. **A position may be banded:** `Bands` of 1–255 strictly ascending bounds of the column's type
   (`Int64`, `Decimal`, `Date`, `Timestamp`). The position indexes the band number, the count of
   bounds `≤` the value, as `Int64`. Reads report band numbers. The bands are part of the
   definition, persisted in the `CreateIndex` record and the index file, and cannot change
   (drop and re-create).
3. **Dirty only on change.** For each mutation and position: a patch that does not name the
   column is unchanged; otherwise, if the row is outside `D_p` and its known latest code in `p`
   equals the after-image's code (value or band), the position is skipped: no bit, no `D_p`
   entry, no move in the timestamp order. A row already in `D_p` is applied as before. A delete
   or an insert always changes. An unresolved latest value (a writer loaded from a file before
   its settle) never equals. Phase 22's patch rule is this rule's image-free case.
4. **Format:** the bitmap kind's record and the index file carry the positions and bands; this
   is a new format generation (catalog payload, WAL segment, manifest magic, index file magic),
   and older databases are refused with `Unsupported` (P2 decision D2).

## Alternatives considered

- **Several single-column indexes, as today:** six writers per product commit and six root
  captures per query, and no place for bands but a client-maintained column.
- **One dirty set for the whole index:** smaller writer state, but a change of one column makes
  the row dirty for every column, so an unfiltered count of `color` would recheck every price
  change's row; per-position sets keep each column's exactness.
- **Composite (tuple) bitmaps, one bitmap per value tuple:** counts per combination, which no
  e-shop facet asks for, and a value space that multiplies.
- **Expression indexes for bands:** general, but needs an expression language in the catalog;
  bands are the one expression facets need.
- **Comparing values only for patches:** leaves full-row updates that keep a value dirty; the
  plan asks for the comparison on every change.

## Consequences

- A put that keeps a facet value costs the writer one code lookup and nothing else in the
  section; the e-shop's five unrelated facets stay clean, and price and stock changes enter
  their banded positions only when the band changes.
- The writer and the index file hold per-position state; the prune iterates positions within
  its existing install bounds.
- Bands are fixed per index; re-banding is a drop and a re-create.
- Revisit with P3's expression support (bands as an expression index) and if facet indexes
  must page out of memory (they are resident, as every bitmap index).
