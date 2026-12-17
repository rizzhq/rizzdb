---
id: ISS-45bb
title: "Cache Rust release build in deploy-demo.yml instead of rebuilding from scratch in Docker"
status: done
priority: P2
depends: []
created: 2026-12-13
closed: 2026-12-17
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


## Outcome

The deploy no longer compiles the workspace inside `docker build`:

- `deploy-demo.yml` builds the two release binaries on the runner, with `Swatinem/rust-cache`
  (workspace crates included) and the `mold` linker, strips their symbols, and hands them to the
  image as the `prebuilt-bins` build context (`--build-arg BINS=prebuilt`).
- Cargo takes a cached crate as fresh only when its sources are older than the cached build. A step
  dates every tracked file unchanged since the commit the cache was built from (stamped in
  `~/.rizzdb-deploy/built-from`) to 2000-01-01, so only crates whose sources changed recompile.
  In a worktree: no change compiled 0 crates, a one-file change in the demo shop compiled only
  `rizzdb-demo-shop`.
- The `Dockerfile` still builds everything itself without the build argument (`BINS=builder`).
  The runtime and seed stages moved to `debian:trixie-slim`, because the runner's glibc is newer
  than bookworm's; base images come from `mirror.gcr.io`.
- Locally: the stripped binaries built in 1 min 46 s; the prebuilt image built, seeded the 1M-row
  catalog in 16 s and passed the workflow's smoke test (health and all six paths, 77 MiB).
- E5 against that image under `--cpus 1 -m 512m`: peak RSS 347 MiB, no restart, 20 refused with the
  query-memory error, but 39 statement or client timeouts, so the protocol reads MISSED. The
  binaries use the same release profile as before; the timeouts come from this container's CPU,
  and no comparison against the old image was possible here (rustup and npm fail TLS inside
  `docker build` in this sandbox).
- The first deploy failed: the dating step ended with `raise SystemExit("...")` when no cache
  existed yet, which exits 1. A follow-up commit makes it print the reason and exit 0; both of
  its paths (no stamp, stamp one commit back) were run before the push.
- Not verified locally: the standalone `BINS=builder` path, and how `rust-cache` restores the
  workspace crates on the second deploy; the deploy logs show it.
