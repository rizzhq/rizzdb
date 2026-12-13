---
id: ISS-0b2s
title: "Fix Round 17 storage P0s: tile JsonShredded decoding/validation and use O(1) zone check for JsonShredded Float64 finiteness"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-0b2s — Fix Round 17 storage P0s: tile JsonShredded decoding/validation and use O(1) zone check for JsonShredded Float64 finiteness

## Goal

Independent Red-Team Round 17 (Domain 1: Storage & Durability) identified 2 P0 resource-bound
defects in `Data::JsonShredded`:

1. **Pre-cap OOM amplification in `JsonShredded` `check_all`, `decode_range`, and `gather`
   (`encoding/mod.rs`, `encoding/decode.rs`):**
   - All three paths eagerly decoded all up-to-128 subcolumns across the full `0..self.q` or
     `sel.len()` range (up to `1_048_576` rows -> >2.1 GiB RAM) before checking
     `MAX_DECOMPRESSED_BYTES`.
   - Fix structurally by processing `Data::JsonShredded` in fixed `1_024`-row tiles across
     `check_all`, `decode_range`, and `gather`, capping cumulative reconstructed JSON bytes
     (plus subcolumn key+value lower bounds) against `MAX_DECOMPRESSED_BYTES` on every tile so
     peak intermediate memory stays bounded to a few MiB.
2. **CPU amplification in `JsonShredded` `Float64` finiteness check (`encoding/mod.rs:1146`):**
   - After `sc.chunk.check_all(Some(&sc.zone), true)?` already validated the exact `Zone`,
     `check_all` called `sc.chunk.get(j)` for every row `0..self.q`, which for `FloatXor` decoded
     an entire 128-value block per row (up to ~17B float decodes on a single point read).
   - Fix structurally with an `O(1)` check on the verified tight `sc.zone` (`min` and `max`
     `ZoneValue::Float` bounds must both be finite).

Add a permanent unit regression test exercising both large-group tiled `JsonShredded` rejection
and `FloatXor` `JsonShredded` `check_all` speed & non-finite rejection.

## Outcome

- **Tiled `JsonShredded` decoding/validation & `O(subcols)` pre-checks (`crates/rizzdb-lsm/src/encoding/mod.rs`, `crates/rizzdb-lsm/src/encoding/decode.rs`):**
  - Added `shredded_leaf_key_min_bytes` (strict leaf-segment lower bound `"<leaf>":<val>`, sound even under shared nested prefixes) and `O(subcols)` zero-decode pre-checks in `check_all` (pigeonhole `(res.q + sc.chunk.q).saturating_sub(self.q)`), `decode_range` (`O(1)` subcolumn `data_index` range counts), and `gather` (non-null subcolumn key sum).
  - Replaced full-range up-front subcolumn materialization in `check_all`, `decode_range`, and `gather` with fixed `1_024`-row tiles, enforcing cumulative `min_total` and `reconstructed_bytes` against `MAX_DECOMPRESSED_BYTES` on every tile so peak intermediate memory stays bounded to a few MiB.
- **`O(1)` `Float64` finiteness check (`crates/rizzdb-lsm/src/encoding/mod.rs`):**
  - Replaced the per-row `sc.chunk.get(j)` loop (which decoded full `FloatXor` 128-value blocks per row) with an `O(1)` endpoint check on the already-verified exact `sc.zone` (`min` and `max` `ZoneValue::Float` bounds must both be finite).
- **Regression test (`crates/rizzdb-lsm/src/encoding/tests/codecs_and_json.rs`):**
  - Added `json_shredded_tiled_cap_and_o1_float_zone_check` (`0.715 s`), verifying 128-subcolumn × 100k-row bomb rejection across `full`, `decode_range`, and `gather`, plus fast `FloatXor` finite acceptance and `+inf` G12 rejection.

