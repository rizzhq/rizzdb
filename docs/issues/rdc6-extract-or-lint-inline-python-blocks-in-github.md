---
id: ISS-rdc6
title: "Extract or lint inline Python blocks in GitHub Actions workflows"
status: done
priority: P3
depends: []
created: 2026-12-17
closed: 2026-12-17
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

## Outcome

- Added `extract_workflow_python_heredocs` and `check_workflow_python` to `scripts/check-scripts.py`
  to extract every inline `python3 <<MARKER` heredoc from `.github/workflows/*.yml` and run both
  `py_compile` and `ruff check --config ruff.toml` against them.
- Expanded `.github/workflows/scripts.yml` trigger paths to `.github/workflows/**` so workflow edits
  are automatically checked in CI, fixed the two inline Python blocks in
  `.github/workflows/deploy-demo.yml` (`PLW1510`, `E731`, imports), and added unit tests in
  `scripts/tests/check_scripts_test.py`.
- Verified with `scripts/check-scripts.py` (64 Python files + 2 workflow inline Python blocks +
  26/26 test modules + `shellcheck`).


