# ADR-0032 — Filtered facet counts and bitmap selection in the planner

- **Status:** accepted
- **Created:** 2026-11-18
- **Amended by:** [ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0041](0041-foundation-crate-and-index-crate.md), [ADR-0044](0044-a-facet-request-s-range-answered-by-a-banded.md), [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md), [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)
- **Related:** [ADR-0008](0008-bitmap-index-candidate-superset.md), [ADR-0024](0024-narrow-table-storage-traits.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0031](0031-bitmap-dirty-only-on-change.md)

## Context

`Txn::facet_counts` (`crates/rizzdb-txn/src/txn.rs:762`, body `index.rs:2183`) counts one
index's values with no filter. A filtered facet query is emulated in the e-shop client
(`crates/rizzdb-bench/src/eshop.rs:747`): one bitmap lookup on the more selective filter, the
rows' columns fetched, the other filters and the counts computed in the client, about 14 ms at
p50. The planner (`crates/rizzdb-query/src/plan.rs:221`) uses the first bitmap index with an
equality conjunct, whatever its selectivity, and never intersects two. V3 (index against column
scan by selectivity) has been open since P0.

## Decision

1. **Filters and disjunctive selections.** A facet request on one table has filters, applied
   to every count, and selections (AND across columns, OR of values within one), each
   excluded from the counts of its own column; `matched` is under all of them. Conjunctive
   counts are expressed as filters.
2. **One engine call** (`Txn::facet_counts_filtered`) over one or several single-column bitmap
   indexes of the table, at the transaction's snapshot with its writes overlaid.
3. **Exactness without fetching clean rows.** Let `W` be the write set's rows of the table and
   `X = W ∪ ⋃ D` over every involved index. Rows outside `X` are counted from the bitmaps
   alone. The recheck set is `R = ((X − W) ∩ (⋃_c E_c ∪ E_all)) ∪ W`, where `E_c` is the
   intersection of the filters and of the selections not on counted column `c`, and `E_all`
   that of every filter and selection (so `matched` is exact with no counted column). A
   request names each column through one index at most, so the exclusion is by column. Rows of `R − W` are read once
   (one projected `multi_get` at the snapshot); rows of `W` are taken from their own images
   (none if deleted), so own inserts and own updates moving a row into a selection count. Each
   row of `R` is evaluated against every filter and selection. By [ADR-0008](0008-bitmap-index-candidate-superset.md)'s superset rule, no
   other committed row can count. Each index's root is captured once per request; roots of
   different indexes need not be the same commit's, because each covers the snapshot.
4. **Bitmap conditions in the planner.** Equalities and `OR`s of equalities on one bitmap
   column are conditions; conditions on several indexes of the table are intersected in one
   scan (`Scan::Bitmap`, replacing `Scan::Index`), with the recheck set `(C ∩ ⋃D) ∪ W`.
5. **Selectivity rule, per storage path.** The candidates' upper bound is the smallest
   condition's cardinality in the captured roots. Automatic selection takes the bitmap scan
   only if that bound is at most a fraction of the table's rows chosen by the path it
   replaces: `BITMAP_MAX_FRACTION_ROW` against the row path, `BITMAP_MAX_FRACTION_COLUMN`
   against a projection or table-columns scan (the alternatives' costs per row differ: a row
   scan ≈ 0.33 µs a row, a column scan a few times less; a fetch ≈ 1.3 µs a row for scattered
   candidates and ≈ 0.54 µs when they share blocks). Defaults 0.3 and 0.1, from that
   density-aware cost model; an earlier revision may set them once from its local sweep before its post
   runs. **Amended by the earlier amendment** (spec note 11, from the `p24-pre` sweep): the
   fraction is chosen by the bitmap path's fetch source, where the bitmap scan reads its rows
   at run time, not by the alternative's format. `BITMAP_MAX_FRACTION_ROW = 0.7` when the
   rows come from the row store or from a projection that holds the needed columns and covers
   the snapshot now (the same no-wait test the bitmap scan makes), whatever the alternative;
   `BITMAP_MAX_FRACTION_COLUMN = 0.002` when they come from a column-primary table's store
   (against the table-columns scan, or a projection that does not cover the snapshot now),
   whose fetches miss the block cache from about 0.3 % of the rows on a table larger than its
   share of the cache. The facet `Fetch` rule reads the table's store and takes the fraction
   of its storage. Primary-key and ordered-index rules keep priority and capture no bitmap root; a
   condition whose index does not cover the snapshot leaves the scan for the residual.
6. **Facet planning** (`rizzdb_query::facets`): the bitmap path when every filter conjunct,
   selection and counted column is bitmap-answerable (falling back to the scan on
   `NotCovered`); otherwise the candidates of `⋃_c E_c ∪ E_all`, each row fetched once
   (`Txn::facet_candidates`), with every filter, selection and the residual evaluated on the
   fetched columns, when within the fraction; otherwise a scan with all of them evaluated per
   batch. All paths give equal counts.

## Alternatives considered

- **Disjunctive counts only, no filters:** a filter on a counted column (color = red, count
  colors) would be excluded from its own counts; filters make conjunctive counts expressible.
- **Recheck every candidate:** what the emulation does; work proportional to the matched rows.
- **Capturing all indexes at one commit:** would need a cross-index publication point in the
  commit section; per-index coverage of the snapshot already gives exact results.
- **One fraction for every storage:** simpler, but the crossover against a row scan (≈ 40–60 %)
  and against a column scan (≈ 8–15 %, from V3 and the density effect) differ several times.
- **A cost model with statistics:** P3's planner; the bitmap cardinality bound is exact,
  available without statistics, and enough to answer V3.

## Consequences

- Facet counts cost container operations proportional to the counted values and the
  conditions, plus reads of the committed dirty candidates, not of the matched rows.
- Plans on tables with bitmap indexes capture their roots at plan time, a fixed cost only when
  no key or ordered rule answers.
- The estimate overestimates intersections of unselective conditions, and the ordered-index
  rule keeps precedence; both are accepted until P3's statistics.
- Revisit the two fractions with statistics in P3, and when the earlier scan changes the column
  path's cost per row.

## Amendments

### 2026-11-26

Changes from the initial decision:

- `BITMAP_MAX_FRACTION_COLUMN` is 0.35, not 0.002 (0.002 → 0.02 → 0.35, P2 decision log rows 33(c) and 59); `BITMAP_MAX_FRACTION_ROW` stays 0.7. The 50 % column lookup misses its 1.25 × gate (rows 34(b), 40(c), 59); a cost-based choice is a P4 item.
- There is no projection fetch source or projection scan; the column fraction applies only against `Scan::TableColumns` ([ADR-0035](0035-resident-projections-retired.md) decision 6).
- "Single-column bitmap indexes" in decisions 2–4 now reads `(index, position)` of a multi-column index ([ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md)).

### 2026-11-27

- `rizzdb-txn`'s `index.rs` is split by ownership: the body of `Txn::facet_counts` (the Context's `index.rs:2183`) is `Txn::facet_counts_unguarded` in `crates/rizzdb-txn/src/index/read.rs`, unchanged.

### 2026-11-29 — [ADR-0041](0041-foundation-crate-and-index-crate.md)

**The facet algebra is in `rizzdb-index`.**

In the commit that moves it ([ADR-0041](0041-foundation-crate-and-index-crate.md)). The request types (`FacetRequest`, `FacetSelect`,
`IndexColumn`, `FacetCounts`, `BitmapScan`, `Estimate`) and the algebra of decisions 1–4 are the module `rizzdb_index::facets`, unchanged;
`rizzdb_txn` re-exports the request types at the same paths. The transaction's entry points
(the Context's `Txn::facet_counts`, now `Txn::facet_counts_filtered` and its `try_` and
`_unguarded` forms, `Txn::bitmap_scan`, `Txn::facet_candidates` and the two estimates) stay
in `crates/rizzdb-txn/src/facets.rs`: the read guard, the catalog lookups, the root capture,
the write-set walk, the fetch from the store and the merge.

### 2026-11-29

**A correction of the amendment above.**

Review of item 7, F6. The amendment above says
that the Context's `Txn::facet_counts` is "now `Txn::facet_counts_filtered`". It is not a
renaming: the Context's `Txn::facet_counts` (one index) still exists under that name in
`crates/rizzdb-txn/src/txn.rs`, with its body `Txn::facet_counts_unguarded` in
`crates/rizzdb-txn/src/index/read.rs`, as the amendment of 2026-11-27 says. What stays in
`crates/rizzdb-txn/src/facets.rs` is decision 2's call, `Txn::facet_counts_filtered`, with
`Txn::try_facet_counts_filtered` and `Txn::facet_counts_filtered_unguarded`, beside
`Txn::bitmap_scan`, `Txn::facet_candidates` and the two estimates.

### 2026-11-30

**Cost-based access-path selection replaces fixed selectivity fractions.**

In an earlier revision, `BITMAP_MAX_FRACTION_ROW`
and `BITMAP_MAX_FRACTION_COLUMN` are removed and replaced by `rizzdb_query::cost::choose_bitmap_vs_scan`.
Both `Scan::Bitmap` and `FacetPath::Fetch` now compare an explicit per-row / per-column fetch cost
against the alternative scan cost (`RowScan` or `TableColumnsScan`), accounting for storage format,
scanned vs. fetched column counts, eliminated filter conjuncts, and facet fetch overhead. On a
column-primary table at 50 % selectivity, query bitmap lookups now choose `Scan::Bitmap` (closing
P2 decision log row 59) while facet `Fetch` with a residual filter chooses `FacetPath::Scan`.

### 2026-12-02

**Range conjuncts as row sets from ordered indexes.**

In an earlier revision, an automatic facet
query answers a `<`, `<=`, `>`, `>=` conjunct whose column an ordered index holds after an
equality prefix of single-value filter conditions as a set of row sequences (the index entries
in the range, no row read): `FacetRequest::rows` (intersected with the full-text match), or,
for a non-nullable column whose range holds more than half of the prefix's entries, the
entries outside it as the new `FacetRequest::rows_not` (left out of the visible rows). The
conjunct leaves the residual, so a request whose other conjuncts are conditions takes the
`Bitmap` path instead of `Fetch` or `Scan`. A forced path keeps the conjunct residual.

### 2026-12-02

**The matched rows as a set; a wide range from the column.**

In an earlier revision:

- `Txn::try_facet_matched_rows` returns the rows a request matches (the rows `matched` counts)
  as a set of row sequences: `E_all − ⋃D` from the captured bitmaps, and the rows of
  `E_all ∩ ⋃D` that meet every condition at the snapshot (the counts' recheck read). It answers
  only a transaction without writes on the table (`None` otherwise: the set holds committed
  rows). `facet_rows` pages from this set when the request is the whole query (decision 4's
  candidates read, `Txn::facet_candidates`, stays for a query with a residual).
- A range conjunct of the an earlier revision amendment above is read from the column instead of the
  ordered index when the table is column-primary and the entries to read are more than an
  eighth of its rows: one filtered scan of the column (`Txn::table_columns` with the range),
  whose rows are the same set.

### 2026-12-08

**Keyset cursor pagination for `facet_rows`.**

`Database::facet_rows_after` (`rizzdb_query::facet_rows_after`) extends `facet_rows` with an
exclusive sort-key cursor `after: &[Value]` (matching `order_by` in arity and column types) so
callers can paginate sorted facet results in O(limit) without `OFFSET`:

- Bitmap bucket pruning (`page_by_values`) skips buckets strictly before `after[0]` and applies
  `after[1.]` only inside the boundary bucket.
- Primary-key walks (`walk_pk_sorted`) use `Txn::key_entries_within_range` with an exclusive
  `KeyRange::from_values` bound instead of scanning from the start of the key tree.
- Ordered-index walks (`walk_sorted`) narrow the index scan via `KeyRange::index_tuple`
  (`dir_above = !reverse`, `inclusive = false`) so the seek jumps directly past `after`.
- Column-only and residual-filter fallbacks skip rows not strictly after `after` while still
  reporting the query's full `total`.

### 2026-12-03 — [ADR-0044](0044-a-facet-request-s-range-answered-by-a-banded.md)

Answers numeric/temporal range conjuncts in facet queries via banded bitmap positions and `FacetRequest::rows_not` exclusions.

### 2026-12-07 — [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md)

Extends facet counting and bitmap scan selection to dynamic JSON path bitmap indexes.

### 2026-12-15 — [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)

Moves SQL `BitmapScan` / `JsonBitmapScan` access-path costing and execution into `rizzdb-exec`.

### 2026-12-15 — [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

Evaluates filtered facet counts and `BitmapScan` over multi-layer `.seg` `BitmapSnapshot`s (including hierarchical level-trees).
