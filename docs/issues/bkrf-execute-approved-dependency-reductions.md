---
id: ISS-bkrf
title: "Execute approved dependency reductions, deduplications, and workspace manifest cleanup"
status: done
priority: P2
milestone: MS-0018
depends: [ISS-4kap]
created: 2026-12-08
adrs: [ADR-0050]
closed: 2026-12-08
---

# ISS-bkrf — Execute approved dependency reductions, deduplications, and workspace manifest cleanup

## Goal

Execute the user-approved changes from the direct and transitive dependency audit (`ISS-4kap`),
improving clean/incremental compile time, reducing `target/` and binary disk footprint, and
cleaning up workspace manifest inconsistencies (`[workspace.dependencies]` centralization, crate
version alignment `0.0.0` vs `0.1.0`, feature trimming, duplicate crate elimination such as
`syn`/`rand`/`getrandom`/`crc32c` vs `crc-fast`, and any approved minimal extractions or in-house
replacements, plus `web/` dependency cleanup).

When this issue closes:
- All user-approved dependency changes from `docs/reviews/dependency-audit-2026-12.md` are merged
  with full test, differential, loom, and frontend verification.
- Exact before/after measurements on the same clean `CARGO_TARGET_DIR` protocol are recorded in
  `## Outcome`: external package count, duplicate version count, clean debug/release/test build
  times, `target/` disk footprint, and release binary sizes.
- Any significant stack or replacement decision is recorded in a concise ADR.

## Outcome

Executed user-approved dependency reductions **D1, D2, D3 (Option B), D4, D5, and D7** from
`docs/reviews/dependency-audit-2026-12.md` and recorded the architectural/stack contract in
[ADR-0050](../adr/0050-minimal-runtime-dependency-surface-and-optional.md).

### Changes landed

- **D1 (`thiserror` removed):** Replaced `#[derive(thiserror::Error)]` on `rizzdb_core::Error`
  with manual `std::fmt::Display` and `std::error::Error` implementations preserving exact
  messages; removed `thiserror` from `rizzdb-core` and root `Cargo.toml`. Zero proc-macro
  crates are now compiled on normal Linux builds.
- **D2 (`proptest` trimmed & isolated from `rizzdb-bench`):** Set
  `proptest = { version = "1", default-features = false, features = ["std"] }` in root
  `Cargo.toml` (dropping `rusty-fork`, `wait-timeout`, `bit-set`, `borsh`, `toml_edit`,
  `winnow`, etc.). Replaced the three `rizzdb_model::history::value_range` calls in
  `rizzdb-bench` with direct `KeyRange::from_values` calls and switched `crash_loop.rs` to
  `rizzdb-seed` directly, removing `rizzdb-model` (and transitively `proptest`) from
  `rizzdb-bench` runtime binaries.
- **D3 Option B (`rand` 0.10 upgrade + zero `rand` in `rizzdb-log` runtime):** Replaced
  `StdVfs::random_u64` with OS-seeded `RandomState` + monotonic `AtomicU64`, and replaced
  `ChaCha8Rng` in `SimVfs` with a self-contained ~55-line `xoshiro256++` PRNG (`SimRng`),
  moving `rand` and `rand_chacha` to `[dev-dependencies]` in `rizzdb-log`. Upgraded workspace
  `rand` and `rand_chacha` from `0.9` to `0.10` (`RngExt`), eliminating duplicate `rand` and
  `rand_core` versions and reducing `getrandom` from 3 versions to 2. Re-pinned the three
  `crash_loop.rs` seeds shifted by `SimRng` (`crash_loop_recovers_every_time`: `5`,
  `PIN_REFERENCE`: `30`, `PIN_LSM`: `70`).
- **D4 (CRC-32C unified onto `crc-fast` via `rizzdb-log`):** Added `rizzdb_log::crc32c` and
  `rizzdb_log::crc32c_append` backed by `crc-fast` (explicitly retaining `features = ["std"]`
  after inspecting `crc-fast 1.10.0` confirmed that disabling `std` disables runtime CPU SIMD
  feature detection and falls back to software tables on generic builds). Removed `crc32c`
  from the workspace and removed direct CRC dependencies from `rizzdb-index`, `rizzdb-lsm`,
  and `rizzdb-txn` (narrowing `INDEX_OUT` in `tools/xtask/src/lint.rs` and updating
  `tests/fixtures/deps/edges.txt`).
- **D5 (`rustls` optional behind `tls` feature + `ureq` removed from `rizzdb-otel`):** Gated
  `rustls` and `rustls-pki-types` in `rizzdb` behind `tls = ["dep:rustls",
  "dep:rustls-pki-types"]` (`default = ["tls"]`), returning `Error::Unsupported` if
  `config.tls` is set without `tls`. Consumers `rizzdb-otel`, `rizzdb-bench`, and
  `rizzdb-demo-shop` now depend on `rizzdb = { workspace = true, default-features = false }`.
  Replaced `ureq` in `crates/rizzdb-otel/tests/otel_backend.rs` with a small `TcpStream`
  HTTP/1.1 helper and removed `ureq` from `rizzdb-otel`. Standalone `rizzdb-otel` now builds
  with only **17 external crates total** (zero TLS/C/proc-macro/rand/HTTP deps).
- **D6 (deferred — still in active production use):** Verified `.github/workflows/deploy-demo.yml`
  still sets `OTEL_EXPORTER_OTLP_ENDPOINT=https://telemetry.googleapis.com` for Cloud Run
  OTLP export to GCP Cloud Trace, so `ureq` is kept in `rizzdb-demo-shop` for now.
- **D7 (workspace manifest cleanup):** Unified all workspace crates onto `version.workspace =
  true` (`0.1.0`) and `publish.workspace = true`, and centralized `stats_alloc`, `tempfile`,
  `rustls`, `rustls-pki-types`, and `proc-macro2` in root `[workspace.dependencies]`.

### Before / after measurements (clean `CARGO_TARGET_DIR`, 2-vCPU Linux VM, Rust 1.99.1)

| Metric | Before (`a9ee07b`, `ISS-4kap`) | After (`ISS-bkrf`) | Delta |
| --- | ---: | ---: | ---: |
| Locked external crates (`Cargo.lock`) | 130 | 102 | -28 (-21.5 %) |
| Duplicate crate versions | 6 (`getrandom` ×3, `rand` ×2, `rand_core` ×2, `syn` ×2, `windows-sys` ×2, `r-efi` ×2) | 3 (`getrandom` ×2, `syn` ×2 [loom/win only], `windows-sys` ×2) | -3 (-50 %) |
| Proc-macro crates compiled on Linux | 4 (`thiserror-impl`, `borsh-derive`, `syn` ×1, etc.) | 0 | -100 % |
| Clean debug `cargo build --workspace` wall | 206.9 s | 173.5 s | -33.4 s (-16.1 %) |
| Clean debug `target/debug` disk | 3.50 GiB | 3.37 GiB | -0.13 GiB (-3.7 %) |
| Clean release `cargo build --workspace --release` wall | 314.5 s | 305.6 s | -8.9 s (-2.8 %) |
| Clean release `target/release` disk | 418.0 MiB | 393.4 MiB | -24.6 MiB (-5.9 %) |
| Standalone `rizzdb-otel` normal external deps | 46+ (incl. `rustls`/`ring`/`thiserror`/`crc32c`/`rand`) | 17 (pure Rust, 0 C, 0 proc-macro, 0 TLS) | -29+ |
| Release binary `rizzdb-demo-shop` (unstripped) | 19.30 MiB | 19.65 MiB | +0.35 MiB |
| Release binary `rizzdb-experiment` (unstripped, standalone) | 15.21 MiB | 15.45 MiB | +0.24 MiB |
| Release binary `rizzdb-server` (unstripped) | 13.75 MiB | 14.09 MiB | +0.34 MiB |
| Release binary `rizzdb-otel` (unstripped, standalone) | 13.58 MiB | 13.86 MiB | +0.28 MiB |

*(Note: unstripped release binaries grew by ~0.3 MiB because `crc-fast` monomorphizes AVX-512
and SSE4.2 CRC tables across WAL/index/LSM paths that previously used `crc32c`; the linker
already dead-stripped unused `rustls` symbols in `rizzdb-otel`, while the optional `tls`
feature eliminates compiling `ring`/`rustls` altogether for standalone embedded builds.)*

### Verification

- `cargo fmt --all --check`: pass
- `cargo clippy --workspace --all-targets -- -D warnings`: pass
- `cargo clippy --workspace --lib --bins -- -D warnings`: pass
- `cargo clippy -p rizzdb --no-default-features --all-targets -- -D warnings`: pass
- `cargo clippy --workspace --all-targets --release -- -D warnings`: pass
- `cargo xtask check-disallowed`: pass (all rules + fixtures, 104 dependency edges, 18 manifests)
- `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` and `--all-features`: pass
- `scripts/records.py check`: pass (0 open suggestions)
- `scripts/check-bench-plain.py`: pass (13/13 commands, `testing: off`, without `rizzdb-model`/`proptest`/`rustls`)
- `cargo nextest run --workspace --profile ci`: 1540 passed, 0 failed
- `cargo test -p rizzdb --no-default-features`: 32 passed + 2 doctests, 0 failed
- `cargo test --doc --workspace`: pass
- `cargo nextest run --release -p rizzdb-bench --test crash_loop`: 10/10 passed
- `cargo nextest run --workspace --release --profile differentials`: 133/133 passed
- Loom (`RUSTFLAGS="--cfg loom -D warnings"`): 45/45 passed (`rizzdb-index` 4, `rizzdb-lsm` 3, `rizzdb-txn` 38)
- Standalone per-crate `cargo check --all-targets` (`rizzdb-base`, `rizzdb-index`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-txn`, `rizzdb-model`): pass
- Full hosted CI and Nightly (`full`, `lsm-tiny`, `storage-column`, `differentials`) triggered after push.


