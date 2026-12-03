# Phase 60 — Key-Lookup Join for a Small Side (ISS-0033)

- **Status:** Done (2026-12-02)
- **Roadmap item:** ISS-0033 (follow-up ISS-0034: join inputs and aggregation state under the memory
  budget)
- **Goal:** A join of a few rows with a large table on its primary key read the whole table: the
  hash join evaluates both inputs completely. The demo's analytics "top 10 products" (`WITH top AS
  (... LIMIT 10) SELECT ... FROM top t JOIN products p ON p.id = t.product_id`) materialized all
  1M products to keep 10: +142 MiB and ~350 ms per run, the largest share of the analytics
  endpoint's +188 MiB that, with other heavy queries at once, exceeded the Cloud Run instance's
  512 MiB (2026-12-02).

## Behavior

`join.rs`, `eval_join_inputs` (both the plain and the projection-pushdown join paths):

- A side is *key-readable* when it is a plain table scan (no filter, no forced access path) whose
  join column, with the join's only key pair, is its one-column primary key.
- When exactly one side is key-readable, the other side is evaluated first. With at most
  `KEY_LOOKUP_MAX_KEYS` (1024) rows, the key-readable side becomes primary-key point reads of the
  other side's distinct non-`NULL` key values (`Reader::get_by_pk_projected`, pruned to the needed
  columns); with more, it is scanned as before. A key column whose type is not the primary key's
  also scans.
- `Inner` joins read either side by key; `Left`, `Semi` and `Anti` only the right side (every left
  row must stay).
- The hash join then runs on the read rows, so the result is the same set of rows. A `WITH` query
  is a materialized virtual table here, which is why "exactly one side is key-readable" decides,
  not the plan node type.

## Tests

- `sql::small_side_joins_on_a_primary_key_read_by_key`: top-10 CTE on the left and on the right of
  an inner join, `LEFT JOIN` with duplicate, `NULL` and missing keys, and 2,500 keys (above the
  cap, scan path); all equal to answers computed in the test.
- Fast tier and release differentials (114/114) unchanged.

## Outcome (1,000,000 products, `--release`, local; anonymous memory)

| Query | Before | After |
| --- | --- | --- |
| Analytics "top 10 products" | 523 ms, +169 MiB | **153-181 ms, +10-37 MiB** |
| `GET /api/analytics` (all queries) | 620-666 ms, +154-188 MiB | **282-313 ms, +7-16 MiB** |
| Peak of the heavy-query series (with Phase 59) | 758 MiB | **367 MiB** |

Not addressed (follow-up ISS-0034): when the small side is the key-readable one (8 categories joined
by `p.category_id = c.id`), the large side is still materialized in full: the SQL preset "Category
Price Stats" takes +50-60 MiB. Join inputs and aggregation state are not counted in
`memory_budget` (only the hash table of the build side is, `join_memory_budget`).
