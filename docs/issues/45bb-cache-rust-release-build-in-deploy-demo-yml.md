---
id: ISS-45bb
title: "Cache Rust release build in deploy-demo.yml instead of rebuilding from scratch in Docker"
status: planned
priority: P2
depends: []
created: 2026-12-13
---

# ISS-45bb — Cache Rust release build in deploy-demo.yml instead of rebuilding from scratch in Docker

## Goal

`crates/rizzdb-demo-shop/Dockerfile` currently runs `COPY . .` directly before
`cargo build --release --locked -p rizzdb-demo-shop --bin rizzdb-demo-shop -p rizzdb-bench --bin rizzdb-sqlbench`
with no Cargo registry/target cache mount, `cargo-chef`, or compiler cache. As a result, every
`deploy-demo.yml` run triggered by a push to `main` invalidates the `COPY . .` layer and performs
a full cold `--release` compilation of all dependencies and workspace crates from scratch (measured
with `cargo --timings`: ~85% of `--release` CPU time is workspace crates and ~15% third-party
dependencies, so dependency-only Docker layer caching would still leave most of the build cold).

Eliminate cold Rust `--release` rebuilds in `.github/workflows/deploy-demo.yml` so unchanged
dependencies and workspace crates are reused across deploys:

1. Prefer building `rizzdb-demo-shop` and `rizzdb-sqlbench` on the `ubuntu-latest` runner using
   `Swatinem/rust-cache` and `mold` (with `CARGO_PROFILE_RELEASE_STRIP=symbols`), then passing the
   compiled binaries into a glibc-compatible runtime Docker stage (aligning the runtime base image
   with the runner's glibc version, e.g. `debian:trixie-slim` or `ubuntu:24.04`, or using a
   matching container/BuildKit cache) before running `--seed-only` to produce the pre-seeded 1M-row
   Cloud Run image.
2. Keep local standalone `docker build -f crates/rizzdb-demo-shop/Dockerfile` working cleanly (e.g.
   via multi-stage target or build arg fallback).
3. Verify that a warm `deploy-demo.yml` run touching only a downstream crate (or docs/web) reuses
   cached artifacts instead of recompiling unchanged workspace crates and dependencies from scratch,
   and that the existing smoke test and Cloud Run memory budget (`< 512 MiB` RSS) remain green.

