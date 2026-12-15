---
id: ISS-bhrr
title: "Flaky rows-fetched bound in facet_rows_bitmap_bucket_pruning under parallel load"
status: planned
priority: P2
depends: []
created: 2026-12-15
---

# ISS-bhrr — Flaky rows-fetched bound in facet_rows_bitmap_bucket_pruning under parallel load

## Goal

`rizzdb-query` `sql::json_facets::facet_rows_bitmap_bucket_pruning_pk_walk_and_eq_prefixed_ordered_walk`
failed once in a full `cargo nextest run -p rizzdb-query -p rizzdb-sql -p rizzdb-server --profile
ci` (`[column] expected <= 16 fetched, got 2705`) and passed 3/3 alone: the rows-fetched bound
depends on timing (background maintenance under parallel load). When this closes, the test
fixes the state it measures (maintenance quiesced or the bound independent of it) and passes
under parallel load repeatedly.
