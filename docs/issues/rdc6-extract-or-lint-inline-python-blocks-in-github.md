---
id: ISS-rdc6
title: "Extract or lint inline Python blocks in GitHub Actions workflows"
status: planned
priority: P3
depends: []
created: 2026-12-17
---

# ISS-rdc6 — Extract or lint inline Python blocks in GitHub Actions workflows

## Goal

Inline Python heredocs under `run:` in `.github/workflows/*.yml` are neither linted by `ruff` nor
syntax-checked by `scripts/check-scripts.py`, allowing silent bugs (such as `raise SystemExit(msg)`
used as a no-op exit 1) to ship unbroken until deploy time.

When this issue closes:
- Non-trivial inline Python blocks in `.github/workflows/` are extracted into `scripts/` (covered
  by `scripts/check-scripts.py`), or `scripts/check-scripts.py` extracts and lints inline Python
  heredocs in workflow YAML files directly.

