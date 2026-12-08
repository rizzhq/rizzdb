---
id: ISS-qdjz
title: "Serialize concurrent EventStore writes and avoid failing checkout after commit"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-qdjz — Serialize concurrent EventStore writes and avoid failing checkout after commit

## Goal

Under concurrent checkout contention, `rizzdb-demo-shop::admin_lifecycle::admin_full_eshop_lifecycle_and_hot_sku_contention` intermittently fails inventory conservation (`committed=1, final_stock=3` instead of `committed + final_stock == 5`):

1. **`EventStore` write race (`crates/rizzdb-events/src/lib.rs`):** `EventStore::mark_batch` (and `unmark` / `flush`) reads `self.cache` under a shared read lock, clones and mutates the roaring chunk bitmap locally, runs `tx.update(...)` + `tx.commit()?`, and only afterward acquires the write lock to overwrite `self.cache`. Two concurrent writers targeting the same `(event, bucket, chunk_hi)` row therefore race in two ways:
   - The second writer can fail with `WriteConflict` from `tx.commit()?`.
   - Even if one commits right after the other, an out-of-order cache update can overwrite the newer bitmap with a stale snapshot, losing a mark.
2. **Post-commit error propagation in `ShopApp::checkout` (`crates/rizzdb-demo-shop/src/shop.rs`):** After `conn.commit()?` has already durably decremented `products.stock` and inserted the order, line 1582 executes `let _ = self.events.mark("purchase", self.current_week, uid)?;`. When `events.mark` returns `WriteConflict`, `checkout` propagates the error as HTTP 500 even though the order and stock decrement already committed.

When this issue closes:
- `EventStore` serializes mutating operations (`mark_batch`, `unmark`, `delete_bucket`, etc.) through a writer mutex (while keeping concurrent readers lock-free against each other on `self.cache`) so concurrent `mark`/`unmark` calls on the same `(event, bucket)` neither fail with `WriteConflict` nor lose marks in the in-memory cache.
- `ShopApp::checkout` does not turn a best-effort post-commit analytics `EventStore::mark` failure into an HTTP 500 after `conn.commit()?` has already succeeded (matching how `track_product_event` is already handled immediately below it).
- A deterministic multi-threaded concurrency test in `rizzdb-events` verifies that concurrent `mark` / `unmark` calls on the same `(event, bucket)` commit without conflict and preserve every mark across reopen.

## Outcome

- Added 64 per-`(event, bucket)` striped writer locks (`write_stripes`) to `EventStore` in `crates/rizzdb-events/src/lib.rs`, acquired in strictly ascending stripe index order via a `u64` bitmask for deadlock-free multi-bucket `mark_batch`, single-bucket `mark`/`unmark`, and cold-bucket disk loads in `ensure_loaded`.
  - Hot-path readers (`count`, `contains`, `users`, `cohort`) remain lock-free against each other on `self.cache` and never acquire writer stripes; idempotent `mark`/`unmark` calls already satisfied in hot cache return immediately without taking a stripe lock.
  - Disjoint `(event, bucket)` writes proceed in parallel and continue to participate in WAL group commit under `Durability::Sync`, while same-`(event, bucket)` mutations and cold-bucket loads are serialized across disk I/O, transaction commit, and cache updates (also preventing LRU eviction from dropping a bucket between load and commit).
- Updated `ShopApp::checkout` in `crates/rizzdb-demo-shop/src/shop.rs` so best-effort post-commit `self.events.mark("purchase", ...)` errors are ignored rather than turning an already-committed order into HTTP 500.
- Added multi-threaded integration tests in `crates/rizzdb-events/tests/concurrency.rs` covering concurrent `mark`/`mark_batch`/`unmark`/readers on the same bucket, tiny-LRU lazy cache eviction under concurrent writes and reads, and `Durability::Sync` on same and disjoint buckets, all verified across database reopen.
- Verified `rizzdb-demo-shop::admin_lifecycle::admin_full_eshop_lifecycle_and_hot_sku_contention` passes 5/5 consecutive stress iterations.
