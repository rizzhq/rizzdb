---
id: ISS-5c8n
title: "Fix Round 15 storage P0s: bound Format-2 JsonShredded output bytes and always memoize DictText Arc sharing across decode_range and gather"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-5c8n — Fix Round 15 storage P0s: bound Format-2 JsonShredded output bytes and always memoize DictText Arc sharing across decode_range and gather

## Goal

Fix both confirmed P0 decompression / memory-amplification bombs from Red-Team Round 15 Domain 1 (Storage & Durability):

1. **Bound `Encoding::JsonShredded` reconstructed output bytes (`crates/rizzdb-lsm/src/encoding/{decode,mod}.rs`):**
   - Enforce a cumulative `MAX_DECOMPRESSED_BYTES` (64 MiB) cap on reconstructed JSON output bytes across `ValueChunk::decode_range`, `ValueChunk::gather`, and `ValueChunk::check_all` (residual check), rejecting crafted low-cardinality dictionary-amplified shredded groups with `StorageCorrupted` before terabyte-scale allocation or CPU exhaustion.
2. **Always memoize `Data::DictText` `Arc` sharing across `decode_range` and `gather` + bound FSST expansion (`crates/rizzdb-lsm/src/encoding/{decode,mod}.rs`):**
   - Replace the `k <= r.len()` / `k <= 4 * sel.len()` memoization bypass in `ValueChunk::decode_range` and `ValueChunk::gather` with a `DictMemo` (`Dense` Vec when `k <= 4 * expected_slots`, `Sparse` HashMap otherwise) so every distinct dictionary entry in a chunk is decoded at most once and shared via `Arc::clone` regardless of dictionary size `k` or type (`Text`, `Bytes`, `Json`).
   - Enforce cumulative `MAX_DECOMPRESSED_BYTES` (64 MiB) across `Data::Fsst`, `Data::DictText` (FSST), `text_dict_after`, and `check_dict_full`.

## Outcome

- Added `DictMemo` (`Dense` Vec when `k <= 4 * expected_slots`, `Sparse` HashMap otherwise) in `crates/rizzdb-lsm/src/encoding/decode.rs` so `Data::DictText` (`Text`, `Bytes`, `Json`) always shares one `Arc` per dictionary entry across repeated codes in both `ValueChunk::decode_range` and `ValueChunk::gather`, and enforces `MAX_DECOMPRESSED_BYTES` (64 MiB) on decompressed FSST dictionary bytes, `text_dict_after`, and `check_dict_full`.
- Enforced `MAX_DECOMPRESSED_BYTES` (64 MiB) across `Data::Fsst` and `Data::JsonShredded` in `ValueChunk::decode_range`, `ValueChunk::gather` (batched subcolumn/residual gathers), `ValueChunk::check_all` (`crates/rizzdb-lsm/src/encoding/mod.rs`), and `ValueChunk::gather_json_subcolumn` (`crates/rizzdb-lsm/src/encoding/json_shred.rs`), including an O(rows) mathematical lower-bound pre-check before reconstructing JSON strings so crafted low-cardinality amplification bombs fail immediately with zero reconstructed JSON allocation.
- Added permanent regression test `json_shredded_decompression_bomb_bounded_and_dict_text_always_shares_arcs` in `crates/rizzdb-lsm/src/encoding/tests/codecs_and_json.rs`.
- Verified via `scripts/check-closeout.py --pre-push` (1573/1573 tests, clippy, fmt, xtask, records) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.
- Friction / suggestions: none.

