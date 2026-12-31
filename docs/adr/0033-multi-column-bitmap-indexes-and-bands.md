# ADR-0033 — Bitmap indexes over several columns, and numeric bands

- **Status:** accepted
- **Created:** 2026-11-18
- **Amended by:** [ADR-0035](0035-resident-projections-retired.md), [ADR-0036](0036-manifest-edit-log.md), [ADR-0044](0044-a-facet-request-s-range-answered-by-a-banded.md)
- **Note:** amended
- **Audit (2026-11-26):** Amended by [ADR-0035](0035-resident-projections-retired.md), [ADR-0036](0036-manifest-edit-log.md). The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Amended:** 2026-11-26: older databases are refused with `Error::UnsupportedFormat {
  file, kind, found, expected }` ([Amendments](#2026-11-26-phase-29a)).
- **Related:** amends [ADR-0031](0031-bitmap-dirty-only-on-change.md) and [ADR-0032](0032-filtered-facet-counts-and-bitmap-selection.md) (below); [ADR-0008](0008-bitmap-index-candidate-superset.md) (superset with recheck), [ADR-0020](0020-stable-column-ids-and-schema-evolution.md)
  (stable column ids), [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md) (synchronous maintenance), [ADR-0022](0022-persisted-representations.md)
  (persisted representations, index files), [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md) (decimal, date, timestamp), [ADR-0031](0031-bitmap-dirty-only-on-change.md) (dirty
  on change), [ADR-0032](0032-filtered-facet-counts-and-bitmap-selection.md) (filtered facet counts); README invariants 1, 3, 5 and 7

## Context

an earlier revision made facet counts one engine call over single-column bitmap indexes. The e-shop
therefore runs six indexes on `products`. Each is its own writer in the commit section, so a
products commit is six applies, and a facet request makes about six root captures. A numeric
facet (price range, in stock) needs a derived column, such as `price_band`, that the workload
computes and patches next to the raw value. The e-shop's in-stock selection would need another
one, `stock_band`, patched by every checkout. The an earlier revision spec moved multi-column indexes and
bands to an earlier revision, with carried rules M3 (no persisted form before its recovery rule) and M5
(every site that reads an indexed value takes the band).

## Decision

1. **Positions.** `IndexKind::Bitmap { columns: Vec<BitmapColumn> }` holds 1–16 distinct, live,
   NOT NULL columns. Each column appears at most once per index, and its place in the list is its
   *position*. The one-column, unbanded form is the index of [ADR-0008](0008-bitmap-index-candidate-superset.md) and keeps its behaviour.
2. **One root, one writer, one dirty set per position.** The index has one root cell, one
   lifecycle and one writer in the commit section. The writer applies each commit once (one
   apply) and publishes the one root. Each position has its own bitmaps, value codes, latest
   values, dirty set D, and its own prune cursor and keep-sets; `lower` and the prune point are
   index-wide (decision 7). [ADR-0031](0031-bitmap-dirty-only-on-change.md)'s rule and [ADR-0008](0008-bitmap-index-candidate-superset.md)'s superset rule hold per
   position. A patch that names none of the index's columns is skipped without an image read. A
   reader captures the index's root once for any number of its positions, and all of them are
   then one commit's state. The prune works on one position at a time and installs into the one
   root. Exhausting a position's code table disconnects and rebuilds the whole index.
3. **Bands.** A position may carry `Bands`: 1–255 strictly ascending bounds of the column's type
   (`Int64`, `Decimal`, `Date` or `Timestamp`, whose `Value` order is SQL order, [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md)). The
   position's value is the band, the number of bounds `≤ v`, as `Value::Int64`. Bitmaps, codes,
   D, dirty on change and counts all use band numbers. Rows never store the band, so every site
   that reads an indexed value computes it from the column: apply, replay, settle, keep-sets,
   rechecks, own images, the build and the default for short rows.
4. **What bands answer.** Band selections and band counts, addressed explicitly
   (`FacetQuery::select_bands`, `count_bands`). A predicate on the raw column is never answered
   by a banded position. The planner resolves equality conditions to the lowest
   `(index, position)` that holds the column unbanded.
5. **Format generation.** The catalog's `CreateIndex` kind 1 carries `count` and, per position,
   the column and its bounds. The index file (magic version 2) carries a per-position block with
   its column, type, bounds, values, bitmaps and D. A new rule X11 checks that the positions and
   bands equal the definition. The generation bumps the manifest magic (v5), the WAL segment
   format (6) and the payload format (5). Older databases are refused with `Unsupported`, and
   nothing is deleted. A version-1 index file under a v5 manifest is a corrupted derived file
   and is rebuilt. Until the index-file format and its recovery tests land, a
   multi-column or banded index is either refused before its `CreateIndex` append, or logged and
   never persisted (a kind 4 `rebuild-required` manifest entry, rebuilt at open).
6. **The patch rule is per position.** A patch that does not name a position's column leaves
   that position untouched: no comparison, no `dirty_since` refresh, no count. The same holds in
   replay.
7. **`lower` and the prune point are index-wide.** An install of one position raises the one
   `lower` for every position, which only narrows coverage.

### What this amends

- **[ADR-0031](0031-bitmap-dirty-only-on-change.md):** decision 1's rule applies per position. the earlier patch-name rule, which [ADR-0031](0031-bitmap-dirty-only-on-change.md)
  folded in per index, is per position (decision 6 above). A banded position compares band
  numbers, not values. Decision 3 (loaded writers) holds per position.
- **[ADR-0032](0032-filtered-facet-counts-and-bitmap-selection.md):** decision 2's "one or several single-column bitmap indexes" becomes positions of
  one or several bitmap indexes. Requests address `(index, position)`. Decision 3's `X` is the
  union of the involved positions' D, and each index is captured once. Decision 4's conditions
  resolve to the lowest unbanded `(index, position)`. Decisions 5 and 6 are unchanged, and the
  facet paths evaluate bands.

### Schema evolution

Positions name stable column ids ([ADR-0020](0020-stable-column-ids-and-schema-evolution.md)). `ADD COLUMN` with a default gives short rows the
default's value, or the default's band at a banded position. `DROP COLUMN` is refused while any
position of any index holds the column, as for single-column indexes today. A definition's
bounds never change; a new definition is a drop and a create.

## Alternatives considered

- **One dirty set shared by all positions:** simpler, but a price change would make every
  count of every other position recheck that row. That is the cost an earlier revision removed.
- **Keep single-column indexes and derived columns:** no format change, but the workload must
  compute and patch derived values in every writer, and a facet still costs one capture and one
  apply per column.
- **A third index kind** (`Facet`) next to `Bitmap { column }`: no mechanical churn, but two code
  paths for one structure, and the one-column case is a one-position index anyway.
- **Bit-sliced or range-encoded indexes** (O'Neil and Quass 1997; FeatureBase BSI): any range
  without fixed bounds, at the cost of one bitmap per bit and O(bits) operations per range. E-shop
  facets show fixed ranges, so bands match the use, and BSI can come later for analytics.
- **Store the band in the row** (a computed stored column): it moves the derived column into
  the engine, and every reader of the row would see it. Bands are a property of the index.

## Consequences

- A products commit is one apply instead of seven, and a facet request is one capture.
  Stock and price changes dirty their positions only when they cross a bound.
- Every index-reading site handles bands. A missed site breaks the superset rule, which is why
  the model and the crash loop carry banded indexes.
- A disconnect at one position takes every position of that index off the bitmap path until
  the rebuild.
- Revisit range predicates over bands, and BSI, with P3's planner and statistics.

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- The format generation moved on: the manifest is v8 and the record payload format is 6; v5–v7 are refused ([ADR-0035](0035-resident-projections-retired.md) decision 5, [ADR-0036](0036-manifest-edit-log.md) decision 7).
- Decision 5's interim rule (refused or `rebuild-required` until the index-file format lands) has expired: index file version 2 exists.

### 2026-11-26

Decision 5's "Older databases are refused with `Unsupported`" no longer holds: a manifest, WAL
segment or record payload of another format is refused with `Error::UnsupportedFormat { file,
kind, found, expected }` ([ADR-0036](0036-manifest-edit-log.md), [ADR-0018](0018-wal-v2-manifest-v2-and-io.md)).

### 2026-12-03

Decision 4 is amended by [ADR-0044](0044-a-facet-request-s-range-answered-by-a-banded.md): in a facet request, range conjuncts (`<`, `<=`, `>`, `>=`)
on the raw column are answered by its banded position (the bands the range touches, the edge
bands' rows outside the range left out). Equality conditions still resolve to an unbanded
position only. SQL declares bands with `BANDS (..)` on a bitmap index's column.
