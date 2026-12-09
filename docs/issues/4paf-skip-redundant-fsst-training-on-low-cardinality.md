---
id: ISS-4paf
title: "Skip redundant FSST training on low-cardinality text and shredded JSON, fast-path reconstruct_json_row"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
adrs: [ADR-0034]
---

# ISS-4paf — Skip redundant FSST training on low-cardinality text and shredded JSON, fast-path reconstruct_json_row

## Goal

Profiling a 1,000,000-product bulk load (`rizzdb-demo-shop --scale 1m --seed-only`) on a 2-vCPU VM (244.0 s total; 103.6 s on a 4-vCPU GitHub Actions runner vs. 58.6 s before `ISS-0170` migrated `products` to `specs JSON`) shows three major hotspots in columnar encoding and JSON reconstruction:

1. **Redundant `FSST` training on low-cardinality text columns and shredded JSON subcolumns (`crates/rizzdb-lsm/src/encoding.rs`):** `candidates()` unconditionally runs 5-pass `FsstEncoder::train()` over all raw strings whenever total bytes >= `FSST_MIN_BYTES` (512 B) before computing `Dict`. On low-cardinality columns (such as the 48 text subcolumns inside `JsonShredded` with 3–5 distinct values each, or `brand`/`color`/`tags`), `Dict` beats `Fsst` by an order of magnitude, yet `compact_table("products")` spent ~33.8 s inside `json_shredded_candidate` largely running ~17,856 discarded `FsstEncoder::train()` passes.
2. **Redundant `FSST`/`Dict` on raw JSON blobs when `JsonShredded` wins (`crates/rizzdb-lsm/src/encoding.rs`):** For `PhysicalType::Json`, `candidates()` runs `Plain`, `Fsst`, `Dict`, and `DictFsst` on the full JSON strings before trying `JsonShredded`, spending 16.9 s during flush + 3.1 s during compaction on discarded raw-JSON `Fsst` passes.
3. **Allocation-heavy `reconstruct_json_row` (`crates/rizzdb-core/src/json.rs`):** Reconstructing a `JsonShredded` row allocates a `serde_json::Map` (`BTreeMap`) and owned `String` keys/values per row before serializing to canonical JSON, even when `residual` is `None` and all subcolumn paths are already flat (single-segment) and strictly sorted in ascending key order (spending ~10.7 s per 1M rows, repeated across compaction and index builds).
4. **Seed compaction order (`crates/rizzdb-demo-shop/src/seed.rs`):** `seed_database` currently builds secondary indexes over thousands of small flushed L0/L1 row groups before calling `db.compact_table`.

When this issue closes:
- `candidates()` in `crates/rizzdb-lsm/src/encoding.rs` evaluates `Dict` before raw `Fsst` and skips raw `Fsst` training when `Dict` is already smaller than the best achievable raw `Fsst` (low-cardinality columns), while keeping `candidate_lengths` exact for tests or verifying all encoding selection invariants.
- For `PhysicalType::Json` with `allow_json_shred`, `encode_slot_inner` tries `JsonShredded` early and skips raw `Fsst`/`Dict`/`DictFsst` when `JsonShredded` already achieves strong compression over `Plain`.
- `reconstruct_json_row` in `crates/rizzdb-core/src/json.rs` has a zero-`serde_json::Map` fast path for flat ascending subcolumn paths without residual that produces byte-identical canonical JSON (verified against the general path on all scalar types including escaping and floats).
- `seed_database` compacts column-primary tables before building secondary indexes.
- Re-measured 1M seed wall time drops substantially with identical data and comparable or smaller on-disk size.

## Outcome

- **Columnar encoding candidate pruning (`crates/rizzdb-lsm/src/encoding.rs`):**
  - Reordered `candidates()` for `PhysicalType::Text | Json | Bytes` so `Dict` (and `DictFsst`) run before raw `Fsst`, and skipped raw `Fsst` symbol-table training whenever `best_len` already beats or ties the exact FSST payload lower bound (`11 + sum(ceil(len / 8))`, since `MAX_SYM_LEN = 8` per `ADR-0034`). Applied the matching lower bound before `DictFsst` training on distinct entries.
  - For `PhysicalType::Json` (`allow_json_shred`), evaluated `JsonShredded` first and skipped raw `Dict`/`DictFsst`/`Fsst` over unshredded JSON blobs whenever `JsonShredded` compresses by at least 2× over `Plain` (`ADR-0049`).
  - Skipped NULL subcolumns in both `reconstruct_shredded_at` (`sc.chunk.is_valid(j)`) and batch `decode_range` (`col.validity()[local_j]`) to avoid decoding/pushing unused NULL slots.
- **Zero-Map JSON reconstruction fast path (`crates/rizzdb-core/src/json.rs`, `crates/rizzdb-core/src/value.rs`):**
  - Added crate-internal `Json::from_canonical_string` and `try_reconstruct_flat_json_row` for flat strictly-ascending subcolumn paths without residual, writing canonical JSON directly into a single pre-sized `String` buffer without allocating `serde_json::Map`/`serde_json::Value` (falling back to the general path for nested, unsorted, duplicate, or residual cases).
- **Seed compaction ordering (`crates/rizzdb-demo-shop/src/seed.rs`):**
  - Moved `db.compact_table(tbl)` ahead of `ensure_indexes(db)` so secondary index builds scan compacted 2 MiB row groups instead of thousands of small flushed L0/L1 chunks.
- **Measured 1M seed (`rizzdb-demo-shop --scale 1m --seed-only`, `--release`, 2-vCPU VM):**
  - Wall time: **244.0 s → 154.3 s** (−89.7 s / −36.8 %, 1.58× faster)
  - User CPU: **267.5 s → 172.3 s** (−95.2 s)
  - Peak RSS: **812.0 MiB → 750.6 MiB** (−61.4 MiB)
  - On-disk size: **216 MiB → 216 MiB** (unchanged)
- **Verification:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `scripts/records.py check`, `cargo nextest run --workspace --profile ci` (1523/1523 passed). New tests: `reconstruct_json_row_flat_fast_path_matches_serde_json` (`rizzdb-core`) and `low_cardinality_text_and_shredded_json_skip_redundant_fsst` (`rizzdb-lsm`).
