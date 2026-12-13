---
id: ISS-mjmj
title: "Fix Round 16 storage P0s: enforce MAX_DECOMPRESSED_BYTES in gather/select_text/check_all and adaptively memoize DictText selection"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-mjmj — Fix Round 16 storage P0s: enforce MAX_DECOMPRESSED_BYTES in gather/select_text/check_all and adaptively memoize DictText selection

## Goal

Independent Red-Team Round 16 (Domain 1: Storage & Durability) identified 2 P0 resource-bound
defects in `crates/rizzdb-lsm/src/encoding/`:

1. **Unbounded memory/CPU amplification on `Checked::Structural` column chunks (`gather` on
   `Data::Plain`, `select_text_pred`, `select_text_pred_candidates`, `dict_text_matches_pred`,
   and `check_all` on FSST `DictText`):**
   - `ValueChunk::gather` only checked `MAX_DECOMPRESSED_BYTES` for `Data::Fsst`, leaving
     `Data::Plain` uncapped when a crafted `Checked::Structural` chunk has alternating offsets
     `[0, L, 0, L, ...]` queried on sparse even rows.
   - `ValueChunk::select_text_pred_candidates` (all arms: `DictText`, `Plain`, `Fsst`),
     `ValueChunk::select_text_pred` (`DictText` and `Fsst`), `dict_text_matches_pred` (FSST),
     and `check_all` (FSST `DictText`) omitted cumulative `MAX_DECOMPRESSED_BYTES` checks.
2. **Per-call `vec![None; *k]` allocation in `select_text_pred_candidates` and `select_text_pred`:**
   - `select_text_pred_candidates` unconditionally allocated `vec![None; *k]` even when called
     with 1 candidate per row on the `LsmColumnScan` merge path (`colscan/mod.rs`), causing
     `O(rows * k)` memory churn on high-cardinality `DictText` groups (up to tens of GiB on
     valid groups and TiB-scale hangs on crafted large-`k` chunks).

Fix both classes structurally while preserving `O(1)` `ValueChunk::structural` point reads:

- Generalize `DictMemo<T>` in `crates/rizzdb-lsm/src/encoding/decode.rs` with a zero-allocation
  inline `Single(Option<(usize, T)>)` mode for `expected_slots <= 1`, `Dense(Vec)` for
  `k <= 4 * expected_slots`, and `Sparse(HashMap)` otherwise, and use it across `decode_range`,
  `gather_dict_text`, `select_text_pred`, and `select_text_pred_candidates`.
- Enforce cumulative `MAX_DECOMPRESSED_BYTES` in `ValueChunk::gather` (`Data::Plain` + `Data::Fsst`),
  `select_text_pred_candidates` (`DictText`, `Plain`, `Fsst`), `select_text_pred` (`DictText`,
  `Fsst`), `dict_text_matches_pred` (FSST), and `check_all` (FSST `DictText`).
- Add permanent unit regression tests covering alternating-offset `Plain`/`DictText` bombs and
  large-`k` single-candidate selection.

## Outcome

Delivered as specified:
- Generalized `DictMemo<T>` in `crates/rizzdb-lsm/src/encoding/decode.rs` with an inline
  zero-allocation `Single(Option<(usize, T)>)` mode for `expected_slots <= 1`, `Dense(Vec)` for
  `k <= 4 * expected_slots`, and `Sparse(HashMap)` otherwise, and wired it into
  `ValueChunk::select_text_pred` and `ValueChunk::select_text_pred_candidates` (eliminating
  per-call `vec![None; *k]` allocations on single-row merge evaluations).
- Enforced cumulative `MAX_DECOMPRESSED_BYTES` across `ValueChunk::gather` (`Data::Plain` +
  `Data::Fsst`), `ValueChunk::select_text_pred_candidates` (`DictText`, `Plain`, `Fsst`),
  `ValueChunk::select_text_pred` (`DictText`, `Fsst`), `dict_text_matches_pred` (FSST), and
  `check_all` (FSST `DictText`), preserving `O(1)` `ValueChunk::structural` point reads.
- Added permanent unit regression test
  `structural_plain_and_dict_select_bounds_and_single_candidate_memo` (`0.170 s`) in
  `crates/rizzdb-lsm/src/encoding/tests/codecs_and_json.rs`.
- Verified locally with `cargo fmt --all --check` and `scripts/check-closeout.py --pre-push`.
