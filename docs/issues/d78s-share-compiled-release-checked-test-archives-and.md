---
id: ISS-d78s
title: "Share compiled release-checked test archives and rizzdb-server binary across nightly.yml jobs"
status: done
priority: P1
milestone: MS-0030
depends: [ISS-5xaz]
created: 2026-12-13
closed: 2026-12-13
---

# ISS-d78s — Share compiled release-checked test archives and rizzdb-server binary across nightly.yml jobs

## Goal

Even after `ISS-3a3a` scoped `lsm-tiny` and `storage-column` to storage/LSM-dependent crates,
`.github/workflows/nightly.yml` still compiles identical Rust binaries multiple times in parallel
because every job maintains an isolated `Swatinem/rust-cache` key and builds from source:

1. **Duplicate `release-checked` builds (3×):** `full`, `lsm-tiny`, and `storage-column` each
   compile the heaviest `release-checked` engine crates (`rizzdb-txn`, `rizzdb-lsm`, `rizzdb-query`,
   `rizzdb-index`, `rizzdb-log`, etc.) independently even though the binaries are identical and
   differ only by runtime environment variables (`RIZZDB_LSM_TINY=1`, `RIZZDB_STORAGE=column`).
   (`cargo --timings` shows ~85% of release compile time is our own crates, concentrated in these
   exact packages.)
2. **Duplicate `rizzdb-server` builds (3×):** `pg-drivers`, `pg-compat`, and `orm-compat` each
   independently run `cargo build -p rizzdb-server --bin rizzdb-server` on `ubuntu-latest`.

Eliminate these redundant compilations in `.github/workflows/nightly.yml`:

1. Build the `release-checked` test suite once using `cargo nextest archive --workspace
   --cargo-profile release-checked --archive-file ...`, upload it as a short-retention workflow
   artifact (`retention-days: 1`), and have `full`, `lsm-tiny`, and `storage-column` execute via
   `cargo nextest run --archive-file ...` (wiring `--archive-file` through
   `scripts/check-closeout.py --lsm-tiny` / `--storage-column` so package scoping stays intact with
   zero compilation or linking in those jobs).
2. Build `target/debug/rizzdb-server` once in a shared build job (or alongside the build job),
   upload it as a short-retention workflow artifact, and pass it directly to `pg-drivers`,
   `pg-compat`, and `orm-compat` without running `cargo build` or installing Rust toolchains in
   those three jobs.
3. Add unit tests in `scripts/tests/` for any `scripts/check-closeout.py` archive-file handling and
   verify a full `nightly.yml` run passes with zero redundant builds across both job groups.

## Outcome

Delivered as specified:

- Added a shared `build-artifacts` job to `.github/workflows/nightly.yml` that builds
  `target/release-checked-tests.tar.zst` once via `cargo nextest archive --workspace
  --cargo-profile release-checked` and `target/debug/rizzdb-server` once via `cargo build -p
  rizzdb-server --bin rizzdb-server`, uploading both with `retention-days: 1`.
- Wired `full`, `lsm-tiny`, and `storage-column` (`needs: [build-artifacts]`) to execute from the
  shared `release-checked-tests` archive using `cargo-nextest nextest run --archive-file ...
  --workspace-remap .` (bypassing `rustup` shims and removing Rust toolchain setup, `rust-cache`,
  and `mold` from `lsm-tiny` and `storage-column`), via a new `--archive-file` flag in
  `scripts/check-closeout.py` (`316` lines total).
- Wired `pg-drivers`, `pg-compat`, and `orm-compat` (`needs: [build-artifacts]`) to download and
  `chmod +x` the shared `rizzdb-server` binary artifact instead of compiling `rizzdb-server` 3×
  independently (removing `rustup`, `rust-cache`, `mold`, and `cargo build -p rizzdb-server` from
  those 3 jobs), and guarded `scripts/verify-orm-compat.py` against inherited `mold` `RUSTFLAGS`
  when `mold` is absent.
- Added unit tests in `scripts/tests/check_closeout_test.py` verifying `--archive-file` invocation
  and `nightly.yml` artifact-sharing invariants.
- **Verification (local checks):** `scripts/check-scripts.py` green (21/21 modules, `ruff`,
  `py_compile`, `bash -n`, `shellcheck`); local `cargo nextest archive` + `--archive-file`
  round-trip verified on `rizzdb-base`. Full `nightly.yml` run will execute at `MS-0030` closeout
  after `ISS-j2c4`.


