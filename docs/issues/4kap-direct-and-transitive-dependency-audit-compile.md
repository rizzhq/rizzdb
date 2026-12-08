---
id: ISS-4kap
title: "Direct and transitive dependency audit: compile time, disk footprint, and build-vs-buy evaluation"
status: done
priority: P1
milestone: MS-0018
depends: []
created: 2026-12-08
closed: 2026-12-08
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

## Outcome

Completed the full direct and transitive dependency audit and recorded all baseline measurements,
transitive trees, duplicate-version pullers, and per-dependency keep/replace/extract/hand-roll
evaluations in [docs/reviews/dependency-audit-2026-12.md](../reviews/dependency-audit-2026-12.md).

### Key Baseline Figures (`a9ee07b`, 2-vCPU Linux VM, clean `CARGO_TARGET_DIR`)
- **Clean `cargo build --workspace` (debug):** `206.9 s` wall (`412.1` unit-s; **external deps =
  `249.8` unit-s = `60.6%`**), `target/debug` = `3.5 GiB`.
- **Clean `cargo build --workspace --release`:** `314.5 s` wall (`628.1` unit-s; external deps =
  `155.1` unit-s = `24.7%`), `target/release` = `418 MiB`.
- **Working `target/debug` after pre-push + tests:** **`18.0 GiB`**, dominated not by external
  crates (all `.rlib`s combined are `0.91 GiB`) but by **`12.17 GiB` (`68%`) across 216
  statically-linked test/bin executables** (`89` separate `tests/*.rs` files, 46 in `rizzdb-txn`
  alone) plus `4.7 GiB` `incremental` (feeding directly into `ISS-t47s` / `ISS-2jy4`).
- **Release binaries (unstripped):** `rizzdb-demo-shop` `19.30 MiB`, `rizzdb-experiment`
  `15.21 MiB`, `rizzdb-server` `13.75 MiB`, `rizzdb-otel` `13.58 MiB`.
- **Dependency counts:** 16 direct external Rust crates → 130 locked packages (6 duplicate
  versions: `getrandom` 0.2/0.3/0.4, `rand` 0.9/0.10, `rand_core` 0.9/0.10, `syn` 2/3,
  `windows-sys` 0.52/0.61, `r-efi` 5/6); `web/` has 3 direct npm deps (`preact`, `typescript`,
  `vite`, 66 locked entries, mostly cross-platform `@esbuild/*` binaries).

### Summary of Recommended Actions for `ISS-bkrf` (Pending User Approval)
- **D1:** Remove `thiserror` (~55 LOC hand-written `Display`/`Error` on 1 enum) → drops `syn 3.0.9`,
  `quote`, `thiserror`, `thiserror-impl` (**−33 unit-s** on `rizzdb-core` critical path).
- **D2:** Trim `proptest` to `default-features = false, features = ["std"]` and isolate
  `rizzdb-model`/`proptest` from non-test builds (**−20 crates**, **−32 unit-s** debug / **−24
  unit-s** release on production builds).
- **D3:** Upgrade `rand` / `rand_chacha` `0.9 → 0.10` (Option A: eliminates 5 of 6 duplicates incl.
  `syn 2.0.119`, `zerocopy`, `ppv-lite86`), or also remove `rand` from `rizzdb-log` runtime via
  `RandomState` + tiny PRNG in `SimVfs` (Option B).
- **D4:** Unify `crc32c` + `crc-fast` onto `crc-fast` with `default-features = false` (**−9
  crates** incl. 6 unused `digest` crypto crates).
- **D5:** Gate `rustls` behind `tls` feature in `rizzdb` (drop `logging`) and remove `ureq` from
  `rizzdb-otel` dev-tests.
- **D6 (product choice):** Optionally drop external GCP Cloud Trace OTLP export in
  `rizzdb-demo-shop` if embedded `/monitoring` replaces it (**−36 crates**, **~−100 unit-s** for
  demo Docker builds).
- **D7:** Centralize `stats_alloc`, `tempfile`, `rustls`, `rustls-pki-types`, `proc-macro2` in
  `[workspace.dependencies]` and unify crate versions (`version.workspace = true`).

### Verification
- Research/audit-only issue (no Rust/JS code modified); verified with `scripts/records.py check`.
- No ADR or `README.md` update required yet (any approved stack change gets its ADR in `ISS-bkrf`).


