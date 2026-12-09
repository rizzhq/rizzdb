---
id: ISS-8hv1
title: "RowCache MVCC coherency race on empty-cache fast path"
status: done
priority: P0
milestone: MS-0019
depends: []
split-from: ISS-0rvc
created: 2026-12-09
closed: 2026-12-09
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

## Outcome

Fixed the `RowCache` MVCC coherency race on the empty-cache fast path (`crates/rizzdb-txn/src/lsm/row_cache.rs`, `apply.rs`, `durable.rs`, `read.rs`, `lsm.rs`):

- Switched `RowCache` and `LsmAuthority::write_gen` to loom-aware `rizzdb_base::sync` primitives
  and `atomic::fence(Ordering::SeqCst)`.
- Implemented a fence-based Dekker handshake between `RowCache::insert_if_clean` (acquires shard
  lock → `entries.fetch_add(1, Relaxed)` → `fence(SeqCst)` → `write_gen.load(Acquire) ==
  expected_gen`, adjusting `entries` by `delta - 1` before unlocking) and `LsmAuthority::apply` /
  `schema_changed` / `install_bulk_load` (`write_gen.fetch_add(1, SeqCst)` →
  `RowCache::has_entries_for_writer()` with `fence(SeqCst)` + `entries.load(Acquire) != 0`).
- Fixed `RowCache::clear()` to issue `fence(SeqCst)` and subtract each shard's exact removed count
  under its shard lock instead of `entries.store(0)`, preventing `entries` counter underflow when
  racing an aborted `insert_if_clean` reservation.
- Added fast-tier unit regression tests (`empty_cache_concurrent_fill_never_retains_superseded_or_deleted_row`,
  `clear_with_aborted_insert_keeps_entries_exact`) and two exhaustive `loom` models
  (`loom_row_cache_empty_fast_path_coherency` for both update and delete, and
  `loom_row_cache_clear_concurrent_with_insert`).

**Verification gate:** Local `scripts/check-closeout.py --changed` (`781/781` affected fast-tier
tests) and `RUSTFLAGS="--cfg loom -D warnings" CARGO_TARGET_DIR=target/loom cargo test -p
rizzdb-txn --release --lib loom_row_cache` (`2/2` passed in `0.02 s`).

