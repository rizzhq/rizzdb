---
id: ISS-0zdm
title: "Fix row-storage two-column GROUP BY panic and column-storage nullable LIKE rank panic"
status: done
priority: P0
milestone: MS-0021
depends: []
created: 2026-12-11
closed: 2026-12-11
---

# ISS-0zdm — Fix row-storage two-column GROUP BY panic and column-storage nullable LIKE rank panic

## Goal

Two reproduced P0 SQL query panics from [2026-12-11-claude.md](../reviews/2026-12-11-claude.md)
(Findings 3 and 4):

1. **Row-storage two-column `GROUP BY` panic (`crates/rizzdb-query/src/aggregate.rs:811-828`):**
   `groups_by_hash` reuses cached `CodeTexts` without checking `extra().is_empty()`, causing an
   out-of-bounds index panic after text-column updates introducing values outside the flushed
   dictionary.
2. **Column-storage nullable `LIKE` rank panic (`crates/rizzdb-lsm/src/encoding/select.rs:343`):**
   when non-null value count is an exact multiple of 512 (`RANK_SLOTS`), `data_index(r.end)` indexes
   one past the end.

Fix both defects and add deterministic regression tests crossing dictionary-extra and 512-row rank
boundaries on both row and column storage.

## Outcome

Delivered as specified:

1. **Row-storage two-column `GROUP BY` dictionary-extra fix (`crates/rizzdb-query/src/aggregate.rs`):**
   `groups_by_hash` now requires `d.extra().is_empty()` before reusing cached `CodeTexts` across
   batches sharing the same flushed dictionary `Arc`, preventing out-of-bounds indexing when later
   batches contain post-checkpoint updated strings outside the base dictionary.
2. **Column-storage `RANK_SLOTS` boundary fix (`crates/rizzdb-lsm/src/encoding/mod.rs`):**
   `ValueChunk::data_index` returns `self.q` directly when `i == self.puts`, fixing the off-by-one
   rank-table panic in `select_text_pred` and `select_text_codes` whenever a nullable `TEXT` chunk
   has an exact multiple of 512 (`RANK_SLOTS`) rows.
3. **Regression tests:** added unit test `select_text_and_codes_at_rank_slots_multiples` in
   `crates/rizzdb-lsm/src/encoding/tests/codecs_and_json.rs` (512 and 1,024 rows across Dict and
   unique encodings) and SQL integration tests `two_column_group_by_with_dict_extra_on_both_storages`
   and `nullable_like_at_rank_slots_multiple_on_both_storages` in
   `crates/rizzdb-query/tests/fast/sql/aggregates.rs` covering both `RowStorage::Lsm` and
   `RowStorage::Column`.

Gate: local `scripts/check-closeout.py --fast` passed (1,371/1,371 `ci` nextest tests, fmt,
clippy, xtask, no-default-features, rustdoc, doctests); hosted CI watched on push.
Friction / suggestions: none.

