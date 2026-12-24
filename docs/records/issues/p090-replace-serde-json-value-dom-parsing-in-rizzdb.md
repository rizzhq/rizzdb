---
id: IS-p090
title: "Replace serde_json::Value DOM parsing in rizzdb-core with zero-copy streaming and TrackedVec flat-tape JSON"
status: planned
priority: P1
milestone: MS-0047
depends: [IS-xmnm]
created: 2026-12-24
adrs: [ADR-0113]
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
