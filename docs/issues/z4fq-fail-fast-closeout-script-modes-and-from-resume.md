---
id: ISS-z4fq
title: "Fail-fast closeout script modes and --from resume"
status: done
priority: P2
depends: []
created: 2026-12-09
closed: 2026-12-09
---

# ISS-z4fq — Fail-fast closeout script modes and --from resume

## Goal

`scripts/check-closeout.py --fast` still ran the full unoptimized `cargo nextest run --workspace`
(including ~10-minute `rizzdb-bench::slow` debug crash-loops on 2-vCPU cloud sessions) and ran
expensive steps (`clippy --release`, `nextest --workspace`) ahead of sub-second/few-second gates
(`records check`, `xtask check-disallowed`, `--no-default-features`, standalone `PER_CRATE` checks,
`loom`, `check-bench-plain`), with no way to resume from a failing step.

When closed: `scripts/check-closeout.py` orders every mode strictly fail-fast, makes `--fast` a
~3–4 min local issue-close gate (all static/feature/doc/loom/plain/release-clippy gates + `ci`
nextest, leaving heavy debug crash-loops, release differentials, `lsm-tiny`, and `storage-column`
for the full default mode and `nightly.yml`), and adds `--from STEP` to resume cleanly after a fix.

## Outcome

- Updated `scripts/check-closeout.py`:
  - Fail-fast ordering across `--pre-push`, `--fast`, and full modes: `fmt`, `records check`, and
    `xtask check-disallowed` run first, followed by `clippy`, `--no-default-features`, standalone
    `PER_CRATE` checks, `loom` (`--release`), `check-bench-plain`, `doctests`, `rustdoc`, and
    `clippy --release` before heavy test matrices.
  - `--fast` now runs `nextest --workspace --exclude rizzdb-bench --profile ci` (skipping the four
    heavy Nightly test matrices: full debug `nextest --workspace`, release differentials,
    `RIZZDB_LSM_TINY=1`, and `RIZZDB_STORAGE=column`).
  - Added `--from STEP` (case-insensitive substring match via `slice_from_step`) so interrupted or
    fixed runs resume from any step.
- Updated `scripts/tests/check_closeout_test.py` and `AGENTS.md`.
- **Gate:** Verified locally with `scripts/tests/check_closeout_test.py`, `scripts/check-closeout.py
  --fast --dry-run`, `--from loom --dry-run`, and `scripts/check-scripts.py`; hosted `Scripts` CI
  runs on push.
