---
id: ISS-mgj2
title: "Decoder and wire-protocol fuzzing, scheduled crash campaign, macOS socket CI, and benchmark integrity fixes"
status: planned
priority: P1
milestone: MS-0009
depends: []
created: 2026-12-09
---

# ISS-mgj2 — Decoder and wire-protocol fuzzing, scheduled crash campaign, macOS socket CI, and benchmark integrity fixes

## Goal

Establish continuous fuzzing, scheduled crash campaigns, cross-OS socket verification, and clean
CI/benchmark gates as recommended by all three 2026-12-09 reviews
([Astra](../reviews/2026-12-09-astra.md), [Fable](../reviews/2026-12-09-fable.md),
[Carbon](../reviews/2026-12-09-carbon.md)):

1. **Decoder & wire-protocol fuzz targets + CI corpus replay:** Add fuzz harnesses (structured for
   both `cargo-fuzz`/libFuzzer and fast deterministic corpus replay in `tests/fast`) covering:
   - SQL lexer/parser/binder
   - `pgwire` packet framing & Extended Query state machine (`rizzdb-server`)
   - `rizzdb-http` request parsing
   - On-disk decoders: `.run` chunks (`Plain`, `FOR`, `RLE`, `Delta2`, `FloatXor`, `Dict`, `FSST`,
     `LZ4`, `JsonShredded`), `.fts`, `.jbm`, `.idx`, WAL frames, and `ManifestV2`.
2. **Production-grade CI cadence:**
   - Schedule `.github/workflows/crash-campaign.yml` (currently `workflow_dispatch`-only with 0
     CI runs) on a regular cadence and add a time-bounded fuzz smoke job in `nightly.yml`.
   - Include `pg-drivers.yml` and a targeted `macos-latest` socket/server smoke job in `nightly.yml`
     to prevent OS-monoculture regressions (e.g., BSD inherited `O_NONBLOCK`).
   - Update `docs/development-process.md` so closing a milestone explicitly requires a green full
     `nightly.yml` run on the closing commit.
3. **Benchmark integrity fixes (Astra #5 / Carbon §4.2):**
   - Add a post-workload cross-engine final-state fingerprint in `scripts/bench/eshop_crossdb.py`
     alongside the initial post-seed check.
   - Enforce `memory_mb` via `QueryMemoryPool` for RizzDB in `scripts/bench/compare/compare.py`
     and `crates/rizzdb-bench/src/bin/sqlbench.rs` (currently `None` while DuckDB/ClickHouse are
     capped at 300 MiB).

When this closes: all fuzz targets run deterministically on their committed seed corpora in
`tests/fast` (`< 1 s`) and under a time-bounded fuzz step in `nightly.yml`, `crash-campaign.yml`
runs on a schedule, macOS socket smoke passes in CI, and benchmark drivers verify post-workload
agreement and enforce equal memory caps.
