---
id: ISS-pgq2
title: "Miri, sanitizers, and Kani bound proofs for unsafe code and decoders"
status: planned
priority: P2
milestone: MS-0033
depends: []
created: 2026-12-14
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
