---
id: IS-p090
title: "Replace serde_json::Value DOM parsing in rizzdb-core with zero-copy streaming and TrackedVec flat-tape JSON"
status: done
priority: P1
milestone: MS-0047
depends: [IS-xmnm]
created: 2026-12-24
adrs: [ADR-0113]
closed: 2026-12-25
---

# IS-p090 — Replace serde_json::Value DOM parsing in rizzdb-core with zero-copy streaming and TrackedVec flat-tape JSON

## Goal

Eliminate `serde_json::Value` DOM parsing in `rizzdb-core` (`crates/rizzdb-core/src/json.rs`),
where `parse_doc` currently materializes a full heap tree of `BTreeMap` and `String` nodes
(`10–20x` heap amplification on dense arrays and short-key objects) on every row even for simple
single-path lookups (`json_extract_path`, `json_array_elem`, `json_flatten_scalars`):

1. **Zero-copy streaming path (`O(depth)` heap):** implement a pure-Rust RFC 8259 streaming
   parser for JSON validation, `json_extract_path`, `json_array_elem`, and scalar flattening so
   hot SQL JSON extraction and index backfill require `O(depth)` stack/scratch memory instead of
   building an entire DOM per row.
2. **`TrackedVec`-backed flat tape (`~1.5–2x` input size):** for structured operations that need
   random/repeated traversal (`@>`, `?`, merge/set), parse into a flat token tape backed by
   `TrackedVec` / `QueryAlloc` (`IS-xmnm`) referencing slices of the input string, so 100% of
   transient JSON memory is bounded by `QueryMemoryPool` / `MemoryManager`.
3. **Remove `serde_json` from `rizzdb-core` production dependencies:** keep `serde_json` only in
   edge/tooling crates (`rizzdb-demo-shop`, `rizzdb-bench`) for HTTP/metrics JSON.
4. **Differential & fuzz equivalence against `serde_json`:** add a differential property oracle
   and fuzz target comparing every JSON function and edge case (RFC 8259 validation, UTF-16
   surrogate pairs, arbitrary-precision numbers, deep nesting, escaped keys) against
   `serde_json` to guarantee 100% behavioral parity.

## Behavior

- **Pure-Rust RFC 8259 streaming engine ([`crates/rizzdb-core/src/json/parser.rs`](file:///home/antigravity/rizzhq/rizzdb/crates/rizzdb-core/src/json/parser.rs)):**
  - Iterative `O(depth)` fixed-stack scanner (`MAX_JSON_NESTING_DEPTH = 127`, matching `serde_json`'s
    exact recursion boundary) for `validate_json`, `stream_object_field`,
    `stream_extract_normalized_path`, `stream_array_elem`, and `stream_for_each_indexable` — zero
    DOM tree construction on hot SQL JSON extractors and bitmap/FTS indexing.
  - Strict RFC 8259 string validation and unescaping (`\"`, `\\`, `\/`, `\b`, `\f`, `\n`, `\r`,
    `\t`, `\uXXXX` with strict UTF-16 surrogate-pair decoding rejecting lone high/low surrogates
    and raw control chars `< 0x20`), canonical string escaping (`write_json_str`), canonical
    number normalization (`E` -> `e`, unsigned exponents -> `e+`, matching `serde_json`
    `arbitrary_precision`), and shortest round-trip `f64` formatting (`format_json_f64`).
  - Zero-allocation fast path (`is_already_canonical_json`) in `normalize_json` for already
    compact, sorted, canonical JSON inputs.
- **`TrackedVec`-backed flat token tape ([`crates/rizzdb-core/src/json/tape.rs`](file:///home/antigravity/rizzhq/rizzdb/crates/rizzdb-core/src/json/tape.rs)):**
  - Compact 12-byte `TapeNode` entries inside a single contiguous `TrackedVec<TapeNode>`
    referencing raw slices of `&str`, with `end_idx` jump offsets for `O(1)` subtree skipping.
  - Exposes `JsonTape::parse`, `JsonTape::parse_tracked(input, SharedResources)`, and
    `JsonTape::parse_with_manager(input, manager, class)`, plus `TapeValue::{get_key, get_path,
    get_index, has_key, contains, write_canonical}` and `JsonTape::to_canonical_string()`.
  - Powers `shred_json_batch` and `reconstruct_json_row` in `crates/rizzdb-core/src/json/mod.rs`
    without building `serde_json::Value` / `serde_json::Map` DOM trees.
- **Zero production dependencies in `rizzdb-core`:**
  - Removed `serde_json` from `crates/rizzdb-core/Cargo.toml` `[dependencies]` (moved to
    `[dev-dependencies]` for differential testing only), updated `Json::parse` in `value.rs`,
    removed `Json::from_value(&serde_json::Value)`, and migrated the sole external caller in
    `crates/rizzdb-demo-shop/src/admin/products.rs` to `Json::parse`.

## Tests

- `crates/rizzdb-core/src/json/mod.rs` (`mod tests`):
  - `proptest_differential_parity_against_serde_json` (proptest): compares `Json::parse`,
    canonical fast-path re-parse, `JsonTape::to_canonical_string`, `json_extract_index_*`,
    `json_field_*`, and `json_extract_text` byte-for-byte against `serde_json` across arbitrary
    nested documents.
  - `proptest_f64_formatting_is_shortest_round_trip_rfc8259`: verifies bit-exact IEEE-754
    round-trip, valid RFC 8259 syntax, float marker, and shortest length across arbitrary `u64`
    bit patterns.
  - `proptest_shred_reconstruct_roundtrip_is_exact`: verifies lossless shredding and reconstruction
    across arbitrary nested documents.
  - `rfc8259_edge_cases_and_hostile_inputs_match_serde_json`: verifies 100% accept/reject and
    canonical output parity against `serde_json` across surrogate pairs, duplicate keys, arbitrary
    precision numbers, `1e2`/`1e500`, lone surrogates, control bytes, non-RFC whitespace, and
    nesting depths 127 (valid) vs 128 (rejected).
  - `json_tape_tracks_memory_and_supports_containment_and_has_key`: verifies `TrackedVec`
    accounting, `@>` containment, `?` key check, OOM rejection under tight `MemoryManager`, and
    100% release on drop.
- `crates/rizzdb-core/tests/fast.rs` (`#[global_allocator] CountingAlloc<System>`):
  - `streaming_json_validation_and_extraction_use_o_depth_heap`: proves 0 heap bytes for
    `validate_json`, `json_extract_i64`, `json_extract_f64`, `json_extract_bool`, and
    `json_extract_index_i64` (positive & negative) on 50+ KiB documents; `<= 1 KiB` `O(depth)`
    scratch for `json_for_each_indexable`; and 100% exact `TrackedVec` accounting on `JsonTape`.

## Outcome

- Replaced all `serde_json::Value` DOM parsing in `rizzdb-core` with the pure-Rust RFC 8259
  streaming parser (`json/parser.rs`) and `TrackedVec`-backed flat token tape (`json/tape.rs`),
  making `rizzdb-core` completely dependency-free in production (`cargo tree -p rizzdb-core -e
  normal`).
- Verified 100% behavioral parity against `serde_json` across 512-case proptest differential
  suites, RFC 8259 edge/hostile matrices, and `CountingAlloc` zero-DOM heap proofs.
- Verified with `scripts/check-closeout.py --pre-push`.

