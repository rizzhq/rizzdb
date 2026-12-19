---
id: ISS-pgq2
title: "Miri, sanitizers, and Kani bound proofs for unsafe code and decoders"
status: done
priority: P2
milestone: MS-0033
depends: []
created: 2026-12-14
closed: 2026-12-19
---

# ISS-pgq2 — Miri, sanitizers, and Kani bound proofs for unsafe code and decoders

## Goal

Production crates now enforce zero `unsafe` code via `ADR-0028` (`tools/xtask` confines the only
`unsafe` impl to the test-only `CountingAlloc` in `crates/rizzdb-bench/src/peak.rs`), so Miri over
production `unsafe` is no longer the primary risk. However, real multi-threaded paths in
`rizzdb-server` and `rizzdb-txn`, native/SIMD dependencies, and hand-written binary decoders do
not yet run under sanitizers in CI.

When this closes: `nightly.yml` runs AddressSanitizer (ASan/LSan) and ThreadSanitizer (TSan)
builds over the fast tier (`rizzdb-txn`, `rizzdb-server`, `rizzdb-lsm`, `rizzdb-store`,
`rizzdb-exec`), plus a focused Miri check on `CountingAlloc` if feasible; optionally, narrow Kani
harnesses may cover the smallest fixed-header/varint decoders if maintenance cost stays bounded;
any finding is fixed or filed.

## Outcome

- **Sanitizer nextest profile:** Added `[profile.sanitizer]` to `.config/nextest.toml` (inherits
  `ci` fast-tier filtering with `slow-timeout = { period = "60s", terminate-after = 4 }` so
  instrumented ASan/TSan runs do not false-fail on `ci`'s 5 s cap).
- **Local verification (zero findings):**
  - **Miri (`CountingAlloc`, sole `unsafe` impl per `ADR-0028`):** `cargo +nightly miri test -p rizzdb-bench --lib peak::` — **2/2 PASS**, 0 UB.
  - **ASan + LSan (`detect_leaks=1`):** `RUSTFLAGS="-Zsanitizer=address"` (`release-checked`, `[profile.sanitizer]`) across `rizzdb-store`, `rizzdb-lsm`, `rizzdb-exec`, `rizzdb-txn`, `rizzdb-server` (`--test fast --test suite --lib`) — **716/716 PASS** in 35.3 s, 0 memory errors, 0 leaks.
  - **TSan (`-Zbuild-std`, `halt_on_error=1`):** `RUSTFLAGS="-Zsanitizer=thread"` (`release-checked`, `[profile.sanitizer]`) across the same 5 crates — **716/716 PASS** in 51.5 s, 0 data races.
- **Nightly CI wiring (`.github/workflows/nightly.yml`):** Added `sanitizers-asan`,
  `sanitizers-tsan`, and `miri` jobs (with separate `Swatinem/rust-cache` keys and unset workflow
  `mold` rustflags so sanitizer runtime linking stays clean). Kani was intentionally omitted
  because fixed-header/varint decoders are already exercised by 12 `libFuzzer` + ASan fuzz targets
  and adding Kani toolchain installation would increase CI maintenance cost without covering
  `unsafe` code (which is forbidden in production crates by `ADR-0028`).
- **Real durability bug caught and fixed during TSan run:** `stateful_txn_sequence_matches_model_column`
  surfaced a 9-op failure where a chunked transaction (`ADR-0081`) wrote `KIND_TXN_CHUNK` into WAL
  segment `S_i` and rolled over its `KIND_TXN_COMMIT` into `S_{i+1}`, after which
  `Checkpointer::cleanup` deleted `S_i` prematurely via `SegmentList::covered`. Fixed
  `SegmentList` (`crates/rizzdb-log/src/wal.rs`) to track in-flight chunk pins and committed chunk
  dependency watermarks, seeded recovery pins in `crates/rizzdb-log/src/recovery.rs`
  (`Replayed::chunk_segment_pins`), and added deterministic regression tests in
  `crates/rizzdb-log/src/wal.rs` (`segment_list_covered_pins_chunked_segments_until_commit_covered`)
  and `crates/rizzdb-txn/tests/fast/stateful_sequence.rs`
  (`chunked_commit_spanning_wal_rollover_survives_checkpoint_cleanup_and_reopen`).

