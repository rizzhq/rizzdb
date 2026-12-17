---
id: ISS-7f0y
title: "Add ruff.toml and enforce ruff format --check on scripts/"
status: planned
priority: P2
depends: []
created: 2026-12-17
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

