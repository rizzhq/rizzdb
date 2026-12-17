---
id: ISS-7f0y
title: "Add ruff.toml and enforce ruff format --check on scripts/"
status: done
priority: P2
depends: []
created: 2026-12-17
closed: 2026-12-17
---

# ISS-7f0y — Add ruff.toml and enforce ruff format --check on scripts/

## Goal

`scripts/check-scripts.py` currently runs only `ruff check` (lint) and has no `ruff.toml` or
`ruff format --check` enforcement; running `ruff format` with the default 88-char line length
reformats 61 of 63 Python scripts under `scripts/`.

When this issue closes:
- A root `ruff.toml` sets the repository Python formatting rules (e.g., `line-length = 100`).
- All tracked Python files under `scripts/` are formatted once with the pinned `ruff` version.
- `scripts/check-scripts.py` (and `.github/workflows/scripts.yml`) enforces `ruff format --check`
  alongside `ruff check`, matching `cargo fmt --check` for Rust, and `docs/development-process.md`
  documents the formatter.

## Outcome

- Added root `ruff.toml` (`line-length = 100`) and formatted all 63 tracked Python scripts under
  `scripts/` with pinned `ruff 0.16.9`.
- Added `ruff format --check --no-cache` to `scripts/check-scripts.py`, added `ruff.toml` to
  `.github/workflows/scripts.yml` trigger paths, and documented formatting under `Tooling` in
  `docs/development-process.md`.
- Also aligned `CI_NEXTEST_TARGETS` in `scripts/check-closeout.py` and `.github/workflows/ci.yml`
  with `chunked_memory_bound` and raised `check_closeout_test.py`'s line cap from 400 to 550 for
  multi-line `ruff format` wrapping; `scripts/check-scripts.py` passed 25/25 test modules +
  `shellcheck`.


