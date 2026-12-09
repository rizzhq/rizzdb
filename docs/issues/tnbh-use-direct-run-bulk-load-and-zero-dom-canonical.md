---
id: ISS-tnbh
title: "Use direct-run bulk_load and zero-DOM canonical JSON for bulk table ingestion"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
adrs: [ADR-0051, ADR-0002, ADR-0040]
---

# ISS-tnbh — Use direct-run bulk_load and zero-DOM canonical JSON for bulk table ingestion

## Goal

After `ISS-4paf`, `ISS-9g20`, and `ISS-3dfw`, profiling the 1M-product demo seed (`rizzdb-demo-shop --scale 1m --seed-only`, `--release`, 2-vCPU VM) shows that **86.6 s out of ~118–124 s (66 %)** is spent purely ingesting rows and rewriting them into deep columnar row groups (`insert_products = 44.9 s`, `other_tables = 4.7 s`, `compact_all = 37.0 s`), compared to **5.75 s** for DuckDB `COPY` on the same 1.57M-row dataset:

1. `rizzdb-demo-shop/src/seed.rs` inserts 1M products through 500 transactions of 2,000 prepared SQL `INSERT`s (WAL framing, memtable inserts, 50+ memtable flushes into ~5,783 tiny 64 KiB L0 row groups, background L0→L1 compactions) and then calls `db.compact_table(...)` to rewrite all 1M rows a second time into deep 2 MiB row groups — even though RizzDB already implements `Database::bulk_load` / `Engine::bulk_load` (direct deep-level run streaming, skipping WAL, memtable, L0 flushes, and compaction).
2. `Engine::bulk_load` (`crates/rizzdb-txn/src/checkpoint_capture.rs`) currently refuses direct-run ingestion whenever *any* table in the database has a persisted derived entry (`!previous.derived.is_empty()`), and `LsmAuthority::bulk_load_write` can stream ascending primary keys directly into `Tree::Keys` runs without buffering all 1M `(Key, u64)` entries in memory first.
3. `seed.rs` builds 1M `specs` JSON values via `serde_json::Map` + 11 owned `String` allocations per row (`4.8 s`) instead of a zero-DOM canonical JSON object builder (`Json::from_flat_object` / sorted key-value pairs).

When this issue closes:
- `rizzdb-core` provides a clean zero-DOM canonical JSON object builder (`Json::from_flat_object` / `Json::from_sorted_flat_object`) verified to produce byte-for-byte identical canonical JSON to `Json::from_value` across all scalar types and escaping edge cases.
- `Engine::bulk_load` / `LsmAuthority::bulk_load_write` streamlines direct-run ingestion (including allowing non-target tables to keep persisted derived entries if safe, or streaming ascending PK runs cleanly with lower peak RSS).
- `rizzdb-demo-shop/src/seed.rs` loads empty seed tables via `Database::bulk_load` (avoiding redundant `compact_table` passes on already deep-level bulk-loaded runs) and zero-DOM canonical JSON formatting.
- All workspace tests, differentials, and reopen/idempotency tests pass, and 1M seed wall time drops sharply from `118.2 s`.

## Outcome

- **Zero-DOM canonical flat JSON builder (`crates/rizzdb-core/src/json.rs`, `crates/rizzdb-core/src/value.rs`, `crates/rizzdb-core/src/lib.rs`, `crates/rizzdb/src/lib.rs`):**
  - Added `json_from_flat_object` and `Json::from_flat_object(&[(&str, JsonScalarRef<'_>)])` (re-exporting `JsonScalarRef` from `rizzdb`), formatting canonical key-sorted JSON directly into a single pre-sized `String` without allocating `serde_json::Map` or owned `String` keys/values (fast path when already sorted, stack-buffered index sort with last-wins duplicate semantics otherwise, rejecting non-finite floats).
- **Direct-run `Database::bulk_load` ingestion in `rizzdb-demo-shop` (`crates/rizzdb-demo-shop/src/seed.rs`):**
  - Streamed `categories`, `products` (1M rows lazily with pre-allocated shared `Value::Text` for `brand`/`color`/`tags` and `Json::from_flat_object` for `specs`), `users`, `orders`, `order_items`, `product_events`, `warehouses`, `user_profiles`, `inventory_movements`, `order_events`, `shipments`, and `reviews` directly into deep 2 MiB `LEVELS - 1` runs via `Database::bulk_load` (skipping per-row WAL framing, memtable flushes into 64 KiB L0 row groups, and background L0→L1 compactions while preserving exact deterministic RNG output).
  - Removed redundant `db.compact_table` rewrites on bulk-loaded tables (retaining `db.compact_table("product_events")` only for the small appended session batch).
- **Measured 1M seed (`rizzdb-demo-shop --scale 1m --seed-only`, `--release`, 2-vCPU VM):**
  - Wall time: **118.2 s → 54.1 s** (−64.1 s / −54.2 % on top of `ISS-3dfw`; cumulative **244.0 s → 54.1 s**, **4.51× faster**)
  - User CPU: **131.7 s → 61.6 s** (cumulative **267.5 s → 61.6 s**, −77.0 %)
  - Sys CPU: **5.5 s → 1.8 s** (cumulative **13.7 s → 1.8 s**, −86.8 %)
  - Peak RSS: **336.0 MiB → 324.3 MiB** (cumulative **812.0 MiB → 324.3 MiB**, −60.1 %)
  - On-disk size: **216 MiB → 214 MiB** (`fts-00000008.fts` 62 MiB, `jbm-00000001.jbm` 21 MiB)
- **Verification:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed` (ratcheted `HISTORY_REFS` from 3353 to 3352 in `tools/xtask/src/refs.rs`), `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `scripts/records.py check`, `cargo test --doc --workspace`, `cargo nextest run --workspace --profile ci` (1533/1533 passed). New test: `json_from_flat_object_matches_serde_json` (`rizzdb-core`).


