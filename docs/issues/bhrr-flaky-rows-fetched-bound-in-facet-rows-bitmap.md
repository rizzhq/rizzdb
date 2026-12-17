---
id: ISS-bhrr
title: "Flaky rows-fetched bound in facet_rows_bitmap_bucket_pruning under parallel load"
status: done
priority: P2
depends: []
created: 2026-12-15
closed: 2026-12-17
---

# ISS-bhrr — Flaky rows-fetched bound in facet_rows_bitmap_bucket_pruning under parallel load

## Goal

`rizzdb-query` `sql::json_facets::facet_rows_bitmap_bucket_pruning_pk_walk_and_eq_prefixed_ordered_walk`
failed once in a full `cargo nextest run -p rizzdb-query -p rizzdb-sql -p rizzdb-server --profile
ci` (`[column] expected <= 16 fetched, got 2705`) and passed 3/3 alone: the rows-fetched bound
depends on timing (background maintenance under parallel load). When this closes, the test
fixes the state it measures (maintenance quiesced or the bound independent of it) and passes
under parallel load repeatedly.

## Outcome

The test now settles the engine (`Engine::settle`) after its checkpoint and asserts that the
settled row estimate is the table's 3,000 rows before it measures anything.

- **Cause (from the code; not reproduced):** `walk_pk_sorted` takes the bucket PK walk only
  when `take_n * rows_estimate / kept * 16 <= kept`, and `rows_estimate` sums the distinct keys
  of the row tree's runs. Compaction after the test's checkpoint changes those runs; with the
  estimate above about 3,750 rows, the dense `cat` bucket (540 rows) falls back to reading the
  whole `in_stock` set, which matches the failure's 2,705 rows fetched.
- **Fix:** the bounds are measured on a settled tree, and the estimate they derive from is
  asserted, so a different state fails with its own message instead of a rows-fetched count.
- **Load runs:** the old test passed 96/96 at 12 in parallel, so the race was not reproduced
  here. The fixed test passed 192/192 at 12 in parallel while the full `rizzdb-query` suite ran.
