---
id: IS-amex
title: "Cache CI-warmed Cargo build artifacts for fresh devbox environments"
status: in-progress
priority: P2
depends: []
created: 2026-12-25
---

# IS-amex — Cache CI-warmed Cargo build artifacts for fresh devbox environments

## Goal

Every fresh cloud devbox VM starts with an empty `target/` and `/opt/cargo/registry/`, so the
first `scripts/check-closeout.py --pre-push` or `cargo nextest` run on 4 vCPUs pays a multi-minute
cold build across 146 crates in `Cargo.lock`, 14 workspace crates, `clippy`, `loom`, and `shuttle`.

When this issue closes:
- A GitHub Actions workflow (`.github/workflows/devbox-cache.yml`) builds the `--pre-push`
  artifact set on `ubuntu-24.04` under the devbox's exact paths (`/home/antigravity/rizzhq/rizzdb`,
  `/opt/cargo`, `/opt/rustup`) and flags (`-C link-arg=-fuse-ld=mold`), packs `target/` (minus
  `incremental/` and `doc/`) plus `/opt/cargo/registry/` with PAX nanosecond timestamps and a
  per-file git blob SHA + mtime manifest, and uploads it as a short-lived Actions artifact.
- `scripts/devbox-cache.py` implements `pack` and `restore` (with strict `rustc -vV` / path /
  rustflags compatibility checks, fail-open behavior, and blob-verified mtime restoration that works
  with shallow clones and never leaves stale outputs for modified files), integrated into
  `scripts/setup-devbox.py --with-cache` and documented in `AGENTS.md` and
  `docs/internals/testing.md`.
- Verified live on this fresh devbox VM: restoring the CI-built artifact and running
  `scripts/check-closeout.py --pre-push` achieves near-zero recompilation.

## References

- n/a (tooling and CI caching for developer environments; no engine algorithm changes).
