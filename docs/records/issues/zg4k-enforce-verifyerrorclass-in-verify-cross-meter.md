---
id: IS-zg4k
title: "Enforce VerifyErrorClass in verify/cross, meter retained FTS postings and segmented bitmap evals"
status: done
priority: P1
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-zg4k — Enforce VerifyErrorClass in verify/cross, meter retained FTS postings and segmented bitmap evals

## Goal

Close every P1 and P2 finding from the Round 6 independent blind BARS audit of `index-fmt` and
`seg-orch`:

1. Route every error arm in `crates/rizzdb-txn/src/verify/cross.rs` through single-authority
   `VerifyErrorClass` / `classify_verify_err` so transient `Error::Io` is never misclassified as
   `BlobCorrupted`/`IndexMismatch` and `StorageCorrupted` during JSON projection scanning is never
   downgraded to `IoError`.
2. Charge retained `Arc<PostingList64>` pairs in `LayerPlan::{resolve_exact, resolve_prefix,
   collect_typos}` onto the query `Reservation` so FTS search stays strictly bounded under
   `MemoryClass::Query` even when `cache_bytes == 0` or `BlockCache` bypasses/evicts postings.
3. Wire `Reservation` metering and `check_cancel()` for intermediate `Candidates` bitmaps into
   `facet_matched_rows_segmented` and `bitmap_scan_segmented` (`crates/rizzdb-index/src/segment/eval.rs`),
   update `tracked_roaring.rs` for `roaring 0.12` native `Store::Run` heap accounting, include
   `live_ins`/`live_del` in `BitmapDelta::apply_batch` `approx_bytes`, and meter `dirty`/`affected`/
   `to_fetch` bitmaps in `Txn::fts_exec_snapshot`.

## References

- `crates/rizzdb-txn/src/verify/mod.rs` (`VerifyErrorClass` / `classify_verify_err`).
- `crates/rizzdb-index/src/segment/fulltext/eval/mod.rs` (`resolve_positions` reservation pattern).

## Outcome

- Added single-authority `record_cross_err` in `crates/rizzdb-txn/src/verify/cross.rs` calling
  `classify_verify_err` and routed all 11 error arms (including `push_scan_error_finding` and JSON
  projection scan) through it; added `record_cross_err_and_scan_finding_respect_verify_error_class`.
- Added `posting_pair_bytes` / `charge_posting_pair` in
  `crates/rizzdb-index/src/segment/fulltext/eval/mod.rs` and charged retained `PostingList64` pairs
  in `resolve_exact` (`single_clean_base` and unmasked `Layer::Seg`), `resolve_prefix`, and
  `collect_typos`.
- Wired `Reservation` metering and cooperative cancellation into `facet_matched_rows_segmented` and
  `bitmap_scan_segmented` (`crates/rizzdb-index/src/segment/eval.rs`), updated `tracked_roaring.rs`
  run-container peak estimate and contiguous-run check for `roaring 0.12`, tracked `live_ins`/
  `live_del` deltas in `BitmapDelta::apply_batch`, and metered `dirty`/`affected`/`to_fetch` in
  `Txn::fts_exec_snapshot`.
- Added `fts_zero_cache_retained_postings_and_segmented_bitmap_eval_enforce_bounds` in
  `crates/rizzdb-txn/tests/fast/read_bounds.rs`. Verified with `rizzdb-index` and `rizzdb-txn`
  unit/fast suites and `scripts/check-closeout.py --pre-push`.
