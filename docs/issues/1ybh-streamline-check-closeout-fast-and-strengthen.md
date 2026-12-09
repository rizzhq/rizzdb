---
id: ISS-1ybh
title: "Streamline check-closeout --fast and strengthen friction-capture process"
status: done
priority: P2
depends: []
created: 2026-12-09
closed: 2026-12-09
---

# ISS-1ybh — Streamline check-closeout --fast and strengthen friction-capture process

## Goal

During `ISS-79g1`, `scripts/check-closeout.py --fast` took ~16.5 min on a 2-vCPU cloud devbox
(hitting the 10-minute task timeout mid-run before resuming with `--from`) because `--fast` ran
three cold `--release` builds (`loom`, `check-bench-plain`, `clippy --release`) and eight
per-crate `cargo check` invocations without auto-detecting `mold`/`lld`. Meanwhile, the agent
missed logging that friction because `AGENTS.md`'s closeout checklist placed `issue close` before
running closeout checks and framed suggestion-box friction too narrowly.

When closed:
- `AGENTS.md` and `docs/development-process.md` place closeout verification before final friction
  review and `issue close`, and state a general friction-capture principle covering any unexpected
  slowdown, workaround, ambiguity, or mismatch encountered during a session.
- `scripts/check-closeout.py --fast` runs the fast dev-profile local closeout checks (all CI
  `fast` Rust gates, `--no-default-features`, `doctests`, and `nextest --profile ci`), leaving
  heavy `--release` / per-crate / nightly matrices in the default full closeout and `nightly.yml`.
- `scripts/check-closeout.py` automatically uses `mold` or `lld` on Linux `x86_64` when installed
  and no custom `RUSTFLAGS` are set, and notes when falling back to default `ld`.
- Unit tests in `scripts/tests/check_closeout_test.py` and `scripts/check-scripts.py` pass.

## Outcome

- Updated `AGENTS.md` and `docs/development-process.md` so issue close runs verification checks
  before reviewing the whole session for friction and running `issue close`, and broadened the
  suggestion-box rule to capture any unexpected friction, slowdown, workaround, ambiguity, or
  mismatch rather than narrow categories.
- Streamlined `scripts/check-closeout.py --fast` to stay in the dev profile (all CI `fast` Rust
  gates, `--no-default-features`, `doctests`, and `nextest --profile ci`), keeping heavy
  per-crate, `--release` (`loom`, `check-bench-plain`, `clippy --release`), `rustdoc
  --all-features`, and nightly matrices in the full closeout mode and `nightly.yml`.
- Added automatic Linux `x86_64` fast-linker detection (`mold`, then `lld`, respecting any user or
  step `RUSTFLAGS`) and a one-line startup note when falling back to default `ld`.
- Verified with `scripts/check-scripts.py` (including `ruff`, `shellcheck`, and 6/6 tests in
  `scripts/tests/check_closeout_test.py`), `cargo fmt --all --check`, `cargo xtask
  check-disallowed`, and `scripts/records.py check`.
