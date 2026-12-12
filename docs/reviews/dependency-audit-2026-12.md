---
date: 2026-12-08
reviewer: dependency-audit
status: triaged
scope: "Cargo dependencies, compile time, footprint"
---

# Direct & Transitive Dependency Audit (2026-12-08)

Baseline audit for `MS-0018` (`ISS-4kap`), evaluating every direct dependency and its transitive
subtree across the Rust workspace (`Cargo.toml` / `Cargo.lock`), `tools/standing-driver`, and
`web/` against compile time, binary size, and `target/` disk footprint. Decisions approved here
execute in `ISS-bkrf`.

---

## 1. Executive Summary

- **Clean debug compile time is dominated by external dependencies (`60.6%` of CPU time):**
  `cargo build --workspace` takes **206.9 s** wall (**412.1** unit-secs; **249.8** unit-secs in
  external crates). Top external compile hogs are `rustls` + `ring` + `cc` (~72 unit-secs),
  `thiserror` + `syn 3.0.9` (~33.4 unit-secs on the critical path of `rizzdb-core`), `proptest` +
  `regex-syntax` (~32.1 unit-secs even in non-test builds via `rizzdb-model`/`rizzdb-seed`), and
  `ureq` + `ureq-proto` (~24.2 unit-secs).
- **Clean release compile time is dominated by workspace code (`75.3%`), with `24.7%` external:**
  `cargo build --workspace --release` takes **314.5 s** wall (**628.1** unit-secs; **155.1**
  unit-secs external).
- **`target/` disk bloat (`18.0 GiB` working vs. `3.5 GiB` clean debug) is NOT caused by external
  dependencies:** ALL compiled `.rlib` files (workspace + all 130 external crates combined) occupy
  only **`0.91 GiB`**. Instead, **`12.17 GiB` (`68%` of `target/debug`)** is **216 statically
  linked executables** caused by **89 separate `tests/*.rs` integration test binaries** (46 in
  `rizzdb-txn` alone, ~80–98 MiB each) compiled across `testing`-on and `testing`-off feature sets.
  Consolidating integration test binaries (tracked in `ISS-t47s` / `ISS-2jy4`) will save ~10+ GiB
  and cut link time dramatically.
- **Dependency graph health:** Only **16 direct external Rust crates** and **3 direct npm deps**,
  yielding **130 external crates in `Cargo.lock`** (6 duplicate versions: `getrandom` 0.2/0.3/0.4,
  `rand` 0.9/0.10, `rand_core` 0.9/0.10, `syn` 2/3, `windows-sys` 0.52/0.61, `r-efi` 5/6) and 66
  locked npm entries (mostly cross-platform `@esbuild/*` binaries).
- **Highest-ROI dependency actions (zero behavioral risk):**
  1. **Remove `thiserror`** (~55 LOC hand-written `Display`/`Error` on 1 enum) → deletes
     `thiserror`, `thiserror-impl`, `syn 3.0.9`, `quote`, and removes proc-macro compilation from
     `rizzdb-core` (**−33 CPU-secs** debug).
  2. **Trim `proptest` default features** (`default-features = false, features = ["std"]`) and
     isolate `rizzdb-model`/`proptest` from non-test production builds → drops ~20 transitive
     crates (`rusty-fork`, `wait-timeout`, `bit-set`, `bit-vec`, `borsh`, `toml_edit`, `winnow`,
     etc.) and keeps `proptest` + `regex-syntax` (**~32 CPU-secs**) out of production builds.
  3. **Upgrade `rand` / `rand_chacha` from `0.9` → `0.10`** (or remove `rand` from runtime engine
     entirely via `RandomState` + tiny PRNG in `SimVfs`) → eliminates duplicate `rand`, `rand_core`,
     `getrandom 0.3`, `r-efi 5.3`, `ppv-lite86`, `zerocopy` (`5.6s`), and `syn 2.0.119`.
  4. **Unify CRC-32C (`crc32c` + `crc-fast`) onto one crate**, and drop `crc-fast`'s unnecessary
     `std` feature (which currently pulls `digest`, `crypto-common`, `generic-array`, `typenum`,
     `version_check`, `spin` — 6 unused crypto crates!).
  5. **Feature-gate `rustls` (`tls` feature) in `rizzdb`** and **remove `ureq` from `rizzdb-otel`
     dev-tests** (use a 25-line `TcpStream` helper like `http_api.rs`). Plus decide whether
     `rizzdb-demo-shop` still needs external GCP Cloud Trace HTTPS export (`ureq` + `rustls` +
     `ring` + `webpki-roots` = 36 crates, ~100 CPU-secs debug).
  6. **Manifest hygiene:** Move `stats_alloc`, `tempfile`, `rustls`, `rustls-pki-types`,
     `proc-macro2` into `[workspace.dependencies]` and unify crate versions (`0.0.0` vs. `0.1.0`).

---

## 2. Baseline Measurements

Measured on the 2-vCPU Linux VM (`Rust 1.99.1`, clean `CARGO_TARGET_DIR=/tmp/rizzdb-audit-target`,
commit `a9ee07b`):

| Metric | Baseline | Notes |
| --- | --- | --- |
| Clean `cargo build --workspace` (debug) | **206.9 s** wall (`412.1` unit-s) | External deps: **249.8 unit-s (`60.6%`)**; `target/debug` = **3.5 GiB** |
| Clean `cargo build --workspace --release` | **314.5 s** wall (`628.1` unit-s) | External deps: **155.1 unit-s (`24.7%`)**; `target/release` = **418 MiB** |
| Working `target/debug` (after pre-push + tests) | **18.0 GiB** | `deps` executables (`216` files): **12.17 GiB** (`68%`), `incremental`: **4.7 GiB**, `.rlib`: **0.91 GiB**, `.rmeta`: **0.24 GiB** |
| `rizzdb-server` (release, unstripped) | **13.75 MiB** | Includes `rustls` + `ring` |
| `rizzdb-demo-shop` (release, unstripped) | **19.30 MiB** | Includes `ureq` + `rustls` + `ring` + `webpki-roots` (Dockerfile strips symbols, ~−2.8 MiB) |
| `rizzdb-otel` (release, unstripped) | **13.58 MiB** | Includes `rustls` + `ring` transitively via `rizzdb` (unused!) |
| `rizzdb-experiment` (release, unstripped) | **15.21 MiB** | Includes `proptest` + `regex-syntax` via `rizzdb-model` |
| Direct / locked external Rust crates | **16 direct / 130 locked** | **6 duplicate versions** in `Cargo.lock` |
| Direct / locked `web/` npm packages | **3 direct / 66 locked** | `preact`, `typescript`, `vite`; CI frontend job `11–17 s` |

### Top External Crate Compile Times (Clean Build)

| Crate | Debug (unit-s) | Release (unit-s) | Pulled By |
| --- | ---: | ---: | --- |
| `rustls 0.23.47` | 41.59 s | 27.01 s | `rizzdb` (pgwire TLS), `ureq` |
| `syn 3.0.9` | 18.84 s | (proc-macro) | `thiserror-impl` (`rizzdb-core`) |
| `ureq 3.5.2` | 18.15 s | 12.63 s | `rizzdb-demo-shop`, `rizzdb-otel` (dev) |
| `proptest 1.12.0` | 17.63 s | 13.23 s | `rizzdb-seed`, `rizzdb-model`, dev-tests |
| `thiserror-impl 2.0.21` | 14.60 s | (proc-macro) | `thiserror` (`rizzdb-core`) |
| `regex-syntax 0.8.11` | 14.50 s | 10.52 s | `proptest` (`std` feature) |
| `cc 1.10.0` | 10.02 s | (build-dep) | `ring` build script |
| `roaring 0.10.12` | 8.68 s | 6.49 s | `rizzdb-index`, `rizzdb-events` |
| `ring 0.17.14` (lib + build.rs) | 15.04 s | 17.43 s | `rustls` |
| `ureq-proto 0.7.1` | 6.01 s | 4.13 s | `ureq` |
| `crc-fast 1.10.0` | 5.77 s | 3.98 s | `rizzdb-lsm` |
| `zerocopy 0.8.63` | 5.42 s | 5.62 s | `ppv-lite86` ← `rand_chacha 0.9` |
| `rustls-webpki 0.103.17` | 5.05 s | ~3.5 s | `rustls` |
| `rustix 1.1.6` | 4.73 s | 4.01 s | `rizzdb-log`, `rizzdb-otel` |

### Duplicate Versions in `Cargo.lock`

| Crate | Versions | Pulled By | How to Eliminate |
| --- | --- | --- | --- |
| `rand` | `0.9.5`, `0.10.3` | workspace (`0.9`) vs. `proptest 1.12` (`0.10`) | Upgrade workspace `rand`/`rand_chacha` to `0.10` |
| `rand_core` | `0.9.5`, `0.10.1` | `rand 0.9` vs. `proptest`/`tempfile` (`0.10`) | Fixed by `rand 0.10` upgrade |
| `getrandom` | `0.2.17`, `0.3.4`, `0.4.3` | `ring` (`0.2`), `rand 0.9` (`0.3`), `proptest`/`tempfile` (`0.4`) | `rand 0.10` drops `0.3`; `0.2` remains while `ring 0.17` is used |
| `syn` | `2.0.119`, `3.0.9` | `zerocopy-derive` ← `rand_chacha 0.9` (`2.0`) vs. `thiserror-impl` (`3.0`) | Removing `thiserror` drops `3.0`; `rand 0.10` drops `zerocopy` / `2.0`! |
| `r-efi` | `5.3.0`, `6.0.0` | `getrandom 0.3` vs. `getrandom 0.4` (UEFI target-only) | Fixed by `rand 0.10` upgrade |
| `windows-sys` | `0.52.0`, `0.61.2` | `ring`/`ureq` (`0.52`) vs. `rustix`/`tempfile`/`loom` (`0.61`) | Windows target-only (0 Linux compile cost) |

---

## 3. Per-Dependency Evaluation (Keep vs. Replace/Trim vs. Extract vs. Hand-Roll)

| Direct Dep | Transitive (Excl.) | Current Usage | Options Considered | Recommendation |
| --- | ---: | --- | --- | --- |
| **`thiserror 2.0.21`** | 6 (2) + `syn 3` | 1 enum (`rizzdb-core/src/error.rs::Error`, 38 variants, 0 `#[from]`/`#[source]`) | Keep: +33.4s clean debug on `rizzdb-core` critical path. Hand-roll: ~55 LOC `Display` + `std::error::Error`. | **Implement in-house & remove.** Biggest free compile-time win; deletes `syn 3.0.9`, `quote`, `thiserror`, `thiserror-impl` from engine builds. |
| **`proptest 1.12.0`** | 50 (26) | Randomized histories & properties (`tests/seed`, `tests/model`, dev-tests). Never uses `string_regex`, `fork`, or `timeout`. | Keep default: pulls 25 exclusive crates (`rusty-fork`, `bit-set`, `borsh`, `toml_edit`, `winnow`, `regex-syntax`) & compiles on non-test `cargo build --workspace`. Hand-roll shrinking: high complexity, lower bug-finding quality. | **Keep, trim features (`default-features = false, features = ["std"]`), and isolate from non-test builds** (gate `rizzdb-model` behind `verify` / dev-only). Drops ~20 crates from `Cargo.lock` and removes 32s from production builds. |
| **`rand 0.9.5` + `rand_chacha 0.9.0`** | 16 (1) | Runtime: **1 call** (`StdVfs::random_u64`) + `SimVfs` deterministic faults/streams. Tests/bench: 60+ files. | Keep `0.9`: duplicates `rand`/`rand_core`/`getrandom`/`r-efi` with `proptest 1.12` and pulls `ppv-lite86`+`zerocopy` (`5.6s`)+`syn 2`. Upgrade to `0.10`: eliminates all 5 duplicates. Hand-roll in `rizzdb-log`: `RandomState` for `StdVfs::random_u64` + ~35 LOC ChaCha8/Xoshiro in `SimVfs` removes `rand` from the entire runtime engine. | **Upgrade workspace to `rand 0.10` / `rand_chacha 0.10`** (mandatory dedup), and **optionally remove `rand` from `rizzdb-log` runtime** (approve Option A vs. B below). |
| **`crc-fast 1.10.0` vs. `crc32c 0.6.8`** | 7 (7) vs. 3 (3) | `crc-fast`: 1 function (`rizzdb-lsm/src/sum.rs`) for PCLMULQDQ/PMULL scan throughput; `features = ["std"]` accidentally pulls `digest` + 5 crypto crates. `crc32c`: `rizzdb-log`, `rizzdb-index`, `rizzdb-txn`, `rizzdb-lsm` tests. | Keep both: redundant crates & 6 unused crypto transitive deps. Hand-roll PCLMULQDQ: requires `unsafe` intrinsics (violates ADR-0028). Unify on `crc-fast` with `default-features = false` (0 transitive deps!) or `crc32c` after quick 64 KiB benchmark. | **Unify onto a single CRC-32C crate** (prefer `crc-fast` with `default-features = false` — 1 crate, 0 transitive deps, fastest SIMD — verify CPU detection without `std` and drop `crc32c` + 6 crypto crates). |
| **`rustls 0.23.47` + `rustls-pki-types`** | 26 (0) | Optional pgwire server TLS (`crates/rizzdb/src/server/{mod,wire}.rs`). Unconditionally compiled into `rizzdb-otel`, `rizzdb-bench`, `rizzdb-demo-shop`. | Hand-roll TLS: **never** (security). Replace `ring` with `aws-lc-rs`: heavier C/CMake build. Feature-gate `tls` in `rizzdb` (enabled for `rizzdb-server`, disabled for embedded-only consumers) + drop unused `logging` feature. | **Keep, move to `[workspace.dependencies]`, and gate behind `tls` Cargo feature** in `rizzdb`. Cuts ~72 unit-s from embedded-only builds (`rizzdb-otel`, `rizzdb-bench`). |
| **`ureq 3.5.2`** | 36 (8) | Prod: `crates/rizzdb-demo-shop/src/otel.rs` (HTTPS POST to `https://telemetry.googleapis.com` + HTTP GCE metadata token). Dev-tests: `rizzdb-otel/tests/otel_backend.rs`, `rizzdb-demo-shop/tests/otel_monitoring.rs` (plain localhost HTTP). | Keep in `rizzdb-otel` tests: forces `rizzdb-otel` tests to compile 36 crates (`ureq`+`rustls`+`ring`). Hand-roll HTTPS client for GCP OTLP: ~350 LOC fragile HTTP/1.1 client over `rustls`. Remove external GCP OTLP export if embedded `/monitoring` suffices: drops all 36 crates (~100 unit-s, ~4 MiB) from `rizzdb-demo-shop`. | **Remove `ureq` from `rizzdb-otel` dev-tests** (25-line `TcpStream` helper). In `rizzdb-demo-shop`: **Keep** if Cloud Run keeps exporting to GCP Cloud Trace, OR **remove** if user decides embedded `rizzdb-otel` replaces external Cloud Trace export. |
| **`serde_json 1.0.154`** | 11 (2) | 32 files (`rizzdb-core::Json`, `rizzdb-events`, `rizzdb-otel`, `rizzdb-demo-shop`, `rizzdb-bench`, `xtask`). Already avoids `serde_derive`! | Hand-roll RFC 8259 JSON + float formatting (`zmij`): ~1,200+ LOC, high correctness risk, tiny compile savings (~3–4s). | **Keep.** Already minimal (no `serde_derive` proc-macro). |
| **`roaring 0.10.12`** | 3 (3) | Core bitmap/facet indexes (`rizzdb-index`), FTS postings, `rizzdb-events` cohorts. | Hand-roll Roaring portable format + array/bitmap/run containers: ~3,000+ LOC, high bug risk. | **Keep.** Essential core data structure with only 2 tiny deps (`bytemuck`, `byteorder`). |
| **`rustix 1.1.6`** | 7 (0) | 2 Unix syscalls: `fadvise` (`rizzdb-log/src/vfs.rs`) and `statvfs` (`rizzdb-otel/src/system.rs`). | Replace with raw `libc`: requires `unsafe` exception to ADR-0028 (`unsafe_code = "deny"`) for only ~4.7s compile savings. | **Keep.** Cleanly preserves `unsafe_code = "deny"` across all engine crates. |
| **`loom 0.7.2`** | 30 (19) | 45 concurrency model tests (`--cfg loom` only). | **0.0 s compile time, 0 B binary size** outside explicit loom runs. Hand-rolling a model checker is impractical. | **Keep.** Zero cost in normal/CI/release builds. |
| **`tempfile 3.27.0`** | 14 (0) | Dev-only `tempdir()` in 21 test files (`rizzdb`, `bench`, `demo-shop`, `events`, `otel`). | Keep centralized in `[workspace.dependencies]`: ~1s compile time, 0 exclusive crates. Hand-roll 20-LOC `TempDir` helper in `tests/seed`: removes 1 dev crate (and `fastrand`). | **Centralize in `[workspace.dependencies]`** (keep as dev-only; optional 20-LOC replacement if desired). |
| **`stats_alloc 0.1.10`** | 1 (1) | Dev/bench counting allocator in `rizzdb-log`, `rizzdb-lsm`, `rizzdb-txn`, `rizzdb-bench` (`capture_bound.rs`). Note `rizzdb-bench/src/peak.rs` already has a custom `CountingAlloc` (ADR-0028). | Keep centralized in `[workspace.dependencies]`: 1 tiny crate (<0.3s compile). Replace with shared `CountingAlloc`: saves 1 crate, requires moving `unsafe` allocator out of `peak.rs` (conflicts with ADR-0028 confinement!). | **Keep and centralize in `[workspace.dependencies]`** (preserves ADR-0028 `unsafe` confinement in `peak.rs` alone). |
| **`proc-macro2 1.0.107`** | 2 (0) | `tools/xtask/src/tokens.rs` Rust tokenizer (`span-locations`). | Hand-roll Rust lexer for raw strings, nested comments, lifetimes, byte literals: fragile (~400 LOC) for ~1.5s savings only in `xtask`. | **Keep** and move to `[workspace.dependencies]`. |
| **`tools/standing-driver`** (`postgres`, `rusqlite`) | Excluded from workspace | Standalone cross-DB benchmark driver against PG 16 / SQLite. | Excluded from workspace — 0 impact on normal/CI/release builds. | **Keep as-is.** |
| **`web/`** (`preact`, `typescript`, `vite`) | 66 locked (~10 Linux) | Store, Admin, and Monitoring SPA (`web/src/`). CI job runs in `11–17 s`. | Already minimal (Preact is ~4 KB gzipped, zero UI framework bloat). | **Keep as-is.** |

---

## 4. Recommended Cleanup Plan for `ISS-bkrf` (Awaiting User Approval)

| # | Action | Est. Compile-Time Impact | Est. Crate / Disk Impact | Risk |
| --- | --- | --- | --- | --- |
| **D1** | **Remove `thiserror`** (`~55 LOC` `Display` + `Error` in `rizzdb-core/src/error.rs`) | **−33 unit-s** debug (off `rizzdb-core` critical path!) | −4 crates (`thiserror`, `thiserror-impl`, `syn 3.0.9`, `quote`) | Trivial |
| **D2** | **Trim `proptest` features** (`default-features = false, features = ["std"]`) + isolate `rizzdb-model` from non-test production builds | **−32 unit-s** debug / **−24 unit-s** release on production builds | **−20 crates** in `Cargo.lock` | Low |
| **D3** | **Upgrade `rand` / `rand_chacha` `0.9 → 0.10`** *(Option A)* — or also **remove `rand` from `rizzdb-log` runtime** via `RandomState` + ~35 LOC PRNG in `SimVfs` *(Option B)* | **−6 to −10 unit-s** debug & release | **−7+ crates**; eliminates 5 of 6 duplicate versions (`rand`, `rand_core`, `getrandom 0.3`, `r-efi 5.3`, `syn 2.0.119`, `ppv-lite86`, `zerocopy`) | Low (Option A) / Medium-Low (Option B — updates deterministic `SimVfs` sequences) |
| **D4** | **Unify `crc32c` + `crc-fast` onto `crc-fast` (`default-features = false`)** (after benchmarking SIMD/runtime detection without `std`) | **−4 unit-s** debug & release | **−9 crates** (`crc32c`, `rustc_version`, `semver`, `digest`, `crypto-common`, `generic-array`, `typenum`, `version_check`, `spin`) | Low |
| **D5** | **Gate `rustls` behind `tls` feature in `rizzdb`** (drop `logging` feature) + **remove `ureq` from `rizzdb-otel` dev-tests** | **−70+ unit-s** on embedded/otel builds | Removes `rustls`/`ring` from `rizzdb-otel` & `rizzdb-bench`; removes `ureq` from `rizzdb-otel` tests | Low |
| **D6** | *(Optional — user decision)* **Drop external GCP Cloud Trace OTLP export in `rizzdb-demo-shop`** (rely solely on embedded `rizzdb-otel` `/monitoring`) | **−100 unit-s** for `rizzdb-demo-shop` Docker builds | Removes `ureq` + `rustls` + `ring` + `webpki-roots` (36 crates, ~3–4 MiB) from `rizzdb-demo-shop` | Product decision |
| **D7** | **Workspace manifest cleanup:** centralize `stats_alloc`, `tempfile`, `rustls`, `rustls-pki-types`, `proc-macro2` in `[workspace.dependencies]` and unify crate versions (`version.workspace = true`) | Neutral | Clean single source of truth across 15 manifests | Trivial |

**Combined expected effect of D1–D5 + D7:**
- External crates in `Cargo.lock`: **130 → ~88–90** (−30%+), duplicate versions **6 → 2** (only `ring`'s `getrandom 0.2` & Windows-only `windows-sys 0.52`).
- Clean debug build CPU time: **~−75 to −100 unit-secs** (and up to **−170 unit-secs** for embedded/non-TLS builds).
- Combined with integration test binary consolidation in `ISS-t47s`/`ISS-2jy4`, working `target/debug` drops from **18.0 GiB → ~2–3 GiB**.

## Triage

Triaged and executed in `MS-0018` (`ISS-bkrf`, `ADR-0050`).
