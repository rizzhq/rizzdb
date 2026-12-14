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

The workspace has ~11 `unsafe` sites and many hand-written binary decoders. Neither Miri nor
sanitizers run in CI, and decoder allocation bounds are tested and fuzzed but not proven.

When this closes: `nightly.yml` runs Miri on the crates with `unsafe` (and their pure codec
tests) and AddressSanitizer + ThreadSanitizer builds of the fast tier; Kani harnesses prove
bounded allocation and no panics for the WAL record, manifest, and index-block header decoders
on bounded inputs; any finding is fixed or filed.
