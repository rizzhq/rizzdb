---
id: ISS-d78s
title: "Share compiled release-checked test archives and rizzdb-server binary across nightly.yml jobs"
status: planned
priority: P2
milestone: MS-0030
depends: [ISS-3a3a]
created: 2026-12-13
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

