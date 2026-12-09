---
id: ISS-8hv1
title: "RowCache MVCC coherency race on empty-cache fast path"
status: planned
priority: P0
milestone: MS-0019
depends: []
split-from: ISS-0rvc
created: 2026-12-09
---

# ISS-8hv1 — RowCache MVCC coherency race on empty-cache fast path

## Goal

Fix the MVCC cache-coherency race in `RowCache` independently identified by both the Fable
([finding E3](../reviews/2026-12-09-fable.md)) and Carbon
([finding D6](../reviews/2026-12-09-carbon.md)) reviews:

- `RowCache::insert_if_clean` (`crates/rizzdb-txn/src/lsm/row_cache.rs`) locks the key's shard,
  verifies `write_gen.load(Acquire) == expected_gen`, inserts the entry, unlocks the shard, and
  only then increments `self.entries` (`Ordering::Relaxed`).
- Concurrently, `LsmAuthority::apply` (`crates/rizzdb-txn/src/lsm/apply.rs`) bumps `write_gen`
  and immediately checks `!self.row_cache.is_empty()` (`entries.load(Relaxed) != 0`).
- If the reader is preempted between shard unlock and `apply_delta` (or under StoreLoad
  reordering), `apply` observes `cache_active == false` and skips `row_cache.update_if_present`,
  leaving a superseded or deleted row permanently cached for future `get_by_pk` and `key_owner`
  reads until eviction or DDL (violating Non-Negotiable Invariant 1).

When this closes: `RowCache` cannot retain a superseded or deleted row across any reader/writer
interleaving on an initially empty cache, proven by both a deterministic `loom` model covering
`insert_if_clean` vs `apply`/`update_if_present` and a fast-tier regression test.
