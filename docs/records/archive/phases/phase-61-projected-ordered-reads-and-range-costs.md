# Phase 61 — Projected Ordered-Index Reads and Range Costs (ISS-0036)

- **Status:** Done (2026-12-02)
- **Roadmap item:** ISS-0036
- **Goal:** Fix the root cause behind the demo's OOM and multi-second queries of 2026-12-02. An
  ordered-index read without an `ORDER BY ... LIMIT` pushdown fetched every matching row whole
  (`index_rows`: `multi_get` with `Projection::Rows`, all 22 columns), and a range on an ordered
  index won by rule however many entries it covered.

## Finding: where the memory went

`SELECT COUNT(*) FROM products WHERE category_id = 1 AND price_cents > 0` (an ordered range over
190k of 1M rows) took 3.6 s and left `RssAnon` at ~390 MiB (from 136 MiB after open). A live-heap
snapshot after the query (valgrind massif via `vgdb`, the database still open) showed 180 MB live:
~132 MB of indexes loaded at open (bitmap index `LatestValues`, FTS, bloom filters, run indexes)
and ~34 MB of block cache, within its 32 MiB capacity. Varying the caches confirmed it (retained
after `malloc_trim`: 17 MiB with a 4 MiB budget, 117 MiB with 64 MiB, 176 MiB with 512 MiB): no
leak and no cache over its bound. The rest of the RSS was glibc fragmentation from ~350 MB of small
transient allocations: 190k decoded rows with every column (`Row::new` from
`fetch::Touched::value`, 103 MB; text values, 56 MB) and 190k index entries. The fix is to not
materialize them.

## Behavior

1. **Projected ordered reads** (`rizzdb-txn`, `Txn::index_range_keep_columns`): the entries `keep`
   selects (shared with `index_range_keep`, `index_keep_read`), then the committed rows by one
   projected `multi_get` (`fetch_from_store`, `Projection::Columns`: the storage decodes only the
   needed columns, none for `COUNT(*)`) and the write set's images merged in (`merge_batch`), as a
   batch in `RowId` order. Debug builds keep the Phase 30a recheck of every committed row against
   its entry. `rizzdb-query`'s executor uses it for every ordered read except the chunked
   `ORDER BY ... LIMIT` filter path (already bounded by its chunk); `Reader` gets the method with a
   default that projects `index_range_keep`'s rows (virtual readers forward it).
2. **Range estimates** (`rizzdb-lsm`, `RunHandle::estimate_entries`, `Levels::estimate_entries`):
   the blocks of a run whose key ranges meet `[lower, upper]` (two binary searches over its index,
   loaded at open; no I/O) times its mean entries per block, summed over the tree's runs
   (memtables not counted; versions and tombstones count). `TableReader::index_entries_estimate`
   and `rows_estimate` (row tree's distinct keys) for the LSM authority, `None` elsewhere;
   `Txn::ordered_range_estimate` and `Txn::table_rows_estimate`; `Reader` methods (default
   `None`).
3. **Planner** (`plan.rs`): an ordered read is *bounded* (wins by the Phase 23 rule) only for a
   unique point read or an `ORDER BY ... LIMIT` pushdown (kept rows, or a matching order with the
   chunked early stop); a range alone no longer is. An unbounded read's visited entries: for a
   range, the storage's range estimate; for an equality prefix alone, the Phase 59 bitmap estimate
   of its prefix columns, else the range estimate. A range estimate counts only from
   `RANGE_ESTIMATE_MIN_ENTRIES` (4096) entries: it is block-granular, and below that an ordered
   read is cheap whatever the alternative. With an estimate the read competes as in Phase 59 (the
   bitmap if the cost model prefers it to the full scan and it fetches no more rows; else the full
   scan if the model prefers it to fetching the visited rows; else the ordered read), with the
   range's bounds counted as answered conjuncts. Without one, the ordered read stays.

Results are unchanged; access paths and `EXPLAIN` change.

## Tests

- `ordered_indexes::projected_keep_reads_equal_projected_rows` (reference, LSM and column-primary
  storage): `index_range_keep_columns` equals the projection of `index_range_keep`'s rows for
  `All`, `First`, `Last` and `First { n: 0 }`, with the write set's inserts, updates and deletes,
  and for no column at all.
- `bitmap_planner::an_unbounded_ordered_range_competes_on_cost` (20 000 rows flushed to runs,
  column-primary): the whole-index estimate within 20 000–24 000, the last 100 entries under
  2 000, rows 20 000; the whole range takes the column scan, a range with a 20 % bitmap condition
  the bitmap, a narrow range and an `ORDER BY ... LIMIT` the ordered read; every result equals the
  forced row path's.
- The Phase 24 and Phase 59 planner tests are unchanged and pass.

## Outcome (1,000,000 products, `--release`, local)

| Query | Before | After |
| --- | --- | --- |
| `COUNT(*) WHERE category_id = 1 AND price_cents > 0` | 3,616 ms, `RssAnon` +253 MiB | **18 ms** (bitmap) |
| `COUNT(*) WHERE price_cents > 0` | ~3.9 s | **50 ms** (column scan) |
| `COUNT(*) WHERE price_cents > 0 AND brand = 'NordTech'` | ~4 s | **68 ms** (bitmap) |
| `AVG(rating_tenths) WHERE price_cents > 400000` | — | 53 ms (ordered, projected) |
| Projected ordered `COUNT(*)` over 190k rows (no cost change) | 3,616 ms, +253 MiB | 64 ms, +29 MiB |

Unchanged plans: storefront listings (`ORDER BY ... LIMIT`), `category_id = 3 AND price_cents <
5000` (narrow range, 2 ms), `orders WHERE user_id = 42 ORDER BY id DESC LIMIT 30` (2 ms).
