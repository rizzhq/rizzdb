---
id: ISS-4kap
title: "Direct and transitive dependency audit: compile time, disk footprint, and build-vs-buy evaluation"
status: planned
priority: P1
milestone: MS-0018
depends: []
created: 2026-12-08
---

# ISS-4kap — Direct and transitive dependency audit: compile time, disk footprint, and build-vs-buy evaluation

## Goal

Although RizzDB has only ~15 direct external Rust dependencies across the workspace, `Cargo.lock`
currently pulls in **130 external packages** including **6 duplicate major/minor versions**
(`syn` 2.x + 3.x, `rand` 0.9 + 0.10, `rand_core` 0.9 + 0.10, `getrandom` 0.2 + 0.3 + 0.4,
`windows-sys` 0.52 + 0.61, `r-efi` 5.3 + 6.0), two separate CRC32C crates (`crc32c` in 4 crates and
`crc-fast` in `rizzdb-lsm`), and several proc-macro / HTTP / TLS / testing subtrees (`serde_derive`,
`thiserror-impl`, `borsh-derive`, `ring`, `rustls`, `ureq`, `regex-automata`, `tracing-subscriber`).
Additionally, several dependencies (`stats_alloc`, `tempfile`, `rustls`, `rustls-pki-types`) bypass
`[workspace.dependencies]`, crate versions mix `0.0.0` and `0.1.0`, and `web/` has its own npm
dependency tree (`preact`, `typescript`, `vite`).

We want a rigorous, data-driven evaluation of **every direct dependency and its transitive tree**
so we know where compile time and disk space actually go and whether each piece of functionality is
best kept as a dependency, replaced/unified, partially extracted, or written in-house.

When this issue closes:
- Baseline measurements are captured on a clean `CARGO_TARGET_DIR`:
  - Wall-clock compile time and `cargo build --timings` breakdown for `cargo build --workspace`,
    `cargo build --workspace --release`, and `cargo test --workspace --no-run`.
  - Disk footprint (`du -sh` of `target/` debug, release, test, and `web/node_modules`) and binary
    sizes (`rizzdb-server`, `rizzdb-demo-shop`, `rizzdb-otel`).
  - Full direct-to-transitive dependency tree (`cargo tree`, `cargo tree -d`, feature flags, and
    which crates pull each heavy subtree such as `syn`, `ring`, `borsh`, `regex-automata`,
    `tracing-subscriber`).
- Every direct dependency (runtime and dev/test, Rust and `web/`) has an explicit recommendation in
  a written report (`docs/reviews/dependency-audit-2026-12.md`) comparing 4 options:
  1. **Keep** as-is (with rationale),
  2. **Replace / unify / trim features** (e.g., unify `crc32c` vs. `crc-fast`, eliminate duplicate
     `syn`/`rand`/`getrandom` versions, disable unused default features),
  3. **Extract / vendor** only the minimal routine needed, or
  4. **Implement in-house** (estimating LOC, maintenance/security risk, and expected compile-time +
     disk-space savings).
- The user has a clear prioritized list of concrete changes ready to approve and execute in
  `ISS-bkrf`.

