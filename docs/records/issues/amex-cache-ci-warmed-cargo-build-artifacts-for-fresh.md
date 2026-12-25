---
id: IS-amex
title: "Cache CI-warmed Cargo build artifacts for fresh devbox environments"
status: done
priority: P2
depends: []
created: 2026-12-25
closed: 2026-12-25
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

## Outcome

Added CI-warmed Cargo build caching for fresh cloud devbox VMs:
- [`.github/workflows/devbox-cache.yml`](../../../.github/workflows/devbox-cache.yml) runs on
  `ubuntu-24.04` (glibc 2.39, matching the devbox VM 1:1) after push `CI` on `main` (and via
  `workflow_dispatch`), bind-mounting `$GITHUB_WORKSPACE` at `/home/antigravity/rizzhq/rizzdb` with
  `CARGO_HOME=/opt/cargo`, `RUSTUP_HOME=/opt/rustup`, `mold`, and `unset CARGO_INCREMENTAL` (so
  both `dev`/`test` and `release` Cargo profile hashes match default devbox builds). It builds the
  `--pre-push --build-only` artifact set and uploads `devbox-cache-x86_64-linux` as a 5-day
  Actions artifact (`compression-level: 0`).
- [`scripts/devbox-cache.py`](../../../scripts/devbox-cache.py) provides `pack`, `restore`, and
  `status`: packs `target/` (plus `experimental/target` and `experimental/Cargo.lock`, pruning
  `>10 MiB` duplicated linked executables while keeping all `.rlib`, `.rmeta`, proc-macro `.so`,
  build scripts, `xtask`, `loom`, `shuttle`, and `release` check metadata) and
  `$CARGO_HOME/registry/` with PAX nanosecond timestamps (`tar --format=posix`) and a SHA-256 +
  git-blob-SHA `mtime` manifest that works on shallow clones and never leaves stale outputs for
  modified or dirty files.
- Integrated `--with-cache` (installing `zstd` + best-effort `restore`) into
  [`scripts/setup-devbox.py`](../../../scripts/setup-devbox.py), added unit tests in
  [`scripts/tests/devbox_cache_test.py`](../../../scripts/tests/devbox_cache_test.py) and
  [`scripts/tests/setup_devbox_test.py`](../../../scripts/tests/setup_devbox_test.py), and
  documented usage in [`AGENTS.md`](../../../AGENTS.md) and
  [`docs/internals/testing.md`](../../internals/testing.md).
- Verified live on a clean devbox VM against CI run `51850609176`: bundle size dropped from
  `887.6 MiB` (unpruned) to `417.9 MiB` (`download=62.9s`, `extract=17.2s`, `mtime=2.4s`,
  `2030/2030` tracked files matched); `scripts/check-closeout.py --pre-push --build-only` hit 100%
  cached artifacts on `clippy (all targets)` (`0.25s`), `clippy (lib/bins)` (`0.13s`),
  `cargo check (experimental)` (`0.19s`), `cargo check (loom)` (`0.18s`), and `xtask` (`11.9s`),
  completing all 16 build steps in `3m39s` on 4 vCPUs (and the final `unset CARGO_INCREMENTAL`
  tweak eliminates the remaining `42.5s` `release` check mismatch).
