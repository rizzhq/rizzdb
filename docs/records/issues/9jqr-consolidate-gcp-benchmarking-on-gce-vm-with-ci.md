---
id: IS-9jqr
title: "Consolidate GCP benchmarking on GCE VM with CI-built binaries and remove Cloud Run bench job"
status: done
priority: P2
depends: []
created: 2026-12-25
closed: 2026-12-25
---

# IS-9jqr — Consolidate GCP benchmarking on GCE VM with CI-built binaries and remove Cloud Run bench job

## Goal

Consolidate GCP benchmarking on the GCE measurement VM (`c3-standard-4-lssd`) with release
binaries compiled in GitHub Actions, and remove the obsolete Cloud Run measurement job:

- **Why:** The production demo database (`rizzdb-demo-db`) now runs standalone `rizzdb-server` on
  a GCE VM with persistent disk, leaving Cloud Run solely as a stateless web frontend. The Cloud
  Run bench job (`scripts/bench/cloudrun_job.py`, `scripts/bench/cloudrun-job/`,
  `scripts/bench/compare/Dockerfile`, gateway `POST`/`GET /jobs`) has no real block disk
  (in-memory writable FS, 10–15 ms lazy image-streaming reads) and is no longer relevant.
  Meanwhile, the GCE bench VM still installs `rustup` and cold-compiles from scratch on every run
  (5–10 min overhead), instead of measuring release artifacts built in CI as users receive them.
- **What changes:**
  1. Remove the Cloud Run bench job scripts, Dockerfiles, tests, gateway `/jobs` endpoints, and
     the unused `rizzdb-sqlbench` binary from `crates/rizzdb-demo-shop/Dockerfile`.
  2. Add validated per-commit prebuilt binary staging (`PUT`/`GET /bins/<commit>/...`) to the
     bench gateway and optional `prebuilt` launch flag on `POST /runs`.
  3. Compile portable Debian 12 (`bookworm`, `glibc 2.36`) benchmark binaries in
     `.github/workflows/bench.yml` (with warm Cargo cache), upload gzipped binaries + SHA-256
     manifest through the gateway, and have `scripts/bench/gce_startup.py` download, verify, and
     run them directly (skipping `rustup` and `cargo build` when not required by the suite, while
     preserving VM-build fallback when launching without prebuilt binaries).
  4. Update living documentation (`docs/project/bench-gcp.md`,
     `docs/project/development-process.md`, `scripts/bench/compare/compare.py`), prepare
     `IS-knzh` / `ADR-0113` for a generic `CountingAlloc<A = std::alloc::System>`, and create
     planned milestone `MS-0048` for standalone static `musl` + global allocator evaluation.

## References

- `n/a` (benchmarking harness and CI/GCP tooling consolidation).

## Outcome

Consolidated GCP benchmarking on the GCE Spot VM (`c3-standard-4-lssd`) with CI-compiled
portable binaries and removed the obsolete Cloud Run measurement job:

- **Removed Cloud Run bench job:** deleted `scripts/bench/cloudrun_job.py`,
  `scripts/bench/cloudrun-job/`, `scripts/bench/compare/Dockerfile`, and
  `scripts/tests/cloudrun_job_test.py`; removed `POST`/`GET /jobs` from
  `scripts/bench/gateway/main.py` and `crates/rizzdb-demo-shop/Dockerfile`'s unused
  `rizzdb-sqlbench` binary.
- **CI compilation and binary staging:** added `GET /bins/<commit>` and
  `PUT /bins/<commit>/<name>` (allowlisted `.gz` binaries + `manifest.sha256`, 24 MiB cap) and
  optional `prebuilt` launch flag to `scripts/bench/gateway/main.py`; added
  `scripts/bench/stage-bins.py` (`plan`, deterministic `pack`, atomic `upload` with
  `manifest.sha256` last); updated `.github/workflows/bench.yml` to compile stripped release
  binaries in a Debian 12 (`mirror.gcr.io/library/rust:slim-bookworm`, `glibc 2.36`) container
  with warm Cargo cache; updated `scripts/bench/gh-run.py` and `scripts/bench/gce_startup.py` to
  download, SHA-256 verify, and unpack prebuilt binaries while skipping `rustup`/`cargo build`
  unless required by the suite (preserving `-f prebuilt=false` VM-build fallback).
- **Documentation and roadmap follow-up:** updated `docs/project/bench-gcp.md`,
  `docs/project/development-process.md`, `scripts/bench/compare/compare.py`, `IS-knzh` and
  `ADR-0113` (generic `CountingAlloc<A = std::alloc::System>`), and created planned milestone
  `MS-0048` (`docs/records/milestones/0048-standalone-static-linux-builds-and-global.md`, linked
  in `docs/project/roadmap.md`) for post-`MS-0047` standalone static `musl` + global allocator
  evaluation.
- **Verification:** `scripts/check-scripts.py` (all 31 Python test suites including new
  `stage_bins_test.py`, updated `gateway_test.py` and `gce_startup_test.py`, `ruff`,
  `shellcheck`, workflow YAML/Python checks) and `scripts/records.py check` passed.
