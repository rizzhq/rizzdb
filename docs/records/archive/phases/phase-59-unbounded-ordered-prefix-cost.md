# Phase 59 — An Unbounded Ordered-Index Prefix Competes on Cost (ISS-0032)

- **Status:** Done (2026-12-02)
- **Roadmap item:** ISS-0032
- **Goal:** Stop an ordered index from winning by rule when it bounds no work: an equality prefix
  alone (no range, no `ORDER BY ... LIMIT` pushdown, not a unique point read) visits every matching
  row one index entry at a time. On the demo's 1M products, `SELECT COUNT(*) FROM products WHERE
  category_id = 1` (190k rows) took 3.7 s through `idx_products_cat_price` and 4 ms through the
  bitmap; the SQL playground preset "Laptops by CPU & RAM" took 4.2 s and left the process with
  ~430 MiB of anonymous memory (found in the live walkthrough of 2026-12-02).

## Behavior

The planner's automatic path (`plan.rs`, no forced access path) keeps the Phase 23 rule for an
ordered read that bounds its work: a unique point read, a kept-rows pushdown, an `ORDER BY ...
LIMIT` the index order matches (with its early stop), or a range on the column after the equality
prefix. These are planned as before, and capture no bitmap root.

An ordered read that is an equality prefix alone is *unbounded*. For it:

1. `ordered_estimate`: the rows it visits are the smallest `bitmap_estimate` of its equality
   columns that have a bitmap index. With no such estimate (no bitmap on those columns, or none
   covering the snapshot now) the ordered read stays: today's rule.
2. With an estimate, the bitmap scan of the filter's bitmap conditions wins when the cost model
   prefers it to the full scan (`bitmap_choice`, the Phase 31 model) and its candidates do not
   exceed the ordered read's rows.
3. Otherwise the full scan wins when the cost model prefers it to fetching the ordered read's rows
   (the same `BitmapCostInput`, with the ordered read's rows as candidates); else the ordered read
   stays.

Results are unchanged (every plan returns the forced row path's result in the planner tests); only
the access path and `EXPLAIN` change.

This lifts the Phase 24 known limit "the ordered-index rule keeps precedence even where a bitmap
intersection would be more selective" for unbounded ordered reads whose prefix the bitmap can
estimate (dated amendment in [phase-24-facets-v2.md](phase-24-facets-v2.md)).

## Tests

- `bitmap_planner::an_unbounded_ordered_prefix_competes_on_cost` (new fixture: `c = id % 5` with a
  bitmap index, ordered `(c, v)` and ordered `u` without a bitmap; column- and row-primary): the
  20 % equality takes `BitmapScan ... est=200`, `COUNT(*)` takes no ordered read, while `ORDER BY v
  LIMIT 5`, `c = 1 AND v < 10` and `u = 7` keep their ordered reads. It fails on the Phase 58
  planner.
- The Phase 24 known-limit tests are unchanged and pass: their ordered column `e` has no bitmap,
  so the rule holds there.

## Outcome (1,000,000 products, `--release`, local)

| Query | Before | After |
| --- | --- | --- |
| `COUNT(*) WHERE category_id = 1` | 3,676 ms (`OrderedIndex keep=all`) | **5 ms** (`BitmapScan est=189878`) |
| `COUNT(*) WHERE category_id = 1 AND brand = 'NordTech'` | 3,935 ms | **3 ms** |
| Preset "Laptops by CPU & RAM" (`GROUP BY` + `AVG`) | 4,200 ms | **618 ms** |
| Anonymous memory after these | ~430 MiB | **214 MiB** |

Unchanged plans: the storefront listings (`ORDER BY ... LIMIT`), `orders WHERE user_id = 42 ORDER BY
id DESC LIMIT 30` (no bitmap on `user_id`), and `category_id = 3 AND price_cents < 20000` (a range).
