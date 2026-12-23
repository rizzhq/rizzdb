---
id: ISS-gazx
title: "Port health-report to cargo xtask health, enforce coverage gate, and codify readiness metrics in process"
status: done
priority: P2
depends: []
created: 2026-12-23
closed: 2026-12-23
---

# ISS-gazx — Port health-report to cargo xtask health, enforce coverage gate, and codify readiness metrics in process

## Goal

Port subsystem health telemetry from the temporary Python prototype (`scripts/health-report.py`) into `cargo xtask health` (`tools/xtask/src/health.rs`) over `proc-macro2` tokens per `docs/development-process.md#tooling`, enforce 100% core file coverage and valid oracle paths in `--pre-push` and `ci.yml` (`cargo xtask health --check-coverage`), and codify mandatory milestone-close readiness metric updates plus the readiness-before-features guardrail across `docs/development-process.md`, `AGENTS.md`, `scripts/records.py`, `docs/readiness-rubric.md`, and `docs/roadmap.md`.

## Outcome

- Implemented [`tools/xtask/src/health.rs`](../../tools/xtask/src/health.rs) wired into [`tools/xtask/src/main.rs`](../../tools/xtask/src/main.rs) (`cargo xtask health [--json | --subsystem <slug> | --check-coverage]`), reusing [`tools/xtask/src/tokens.rs`](../../tools/xtask/src/tokens.rs) (`proc-macro2`) and [`tools/xtask/src/count.rs`](../../tools/xtask/src/count.rs) classification with 4 unit tests (24/24 `xtask` tests pass in 0.04s, 0 clippy warnings).
- Removed superseded Python prototype (`scripts/health-report.py` and `scripts/tests/health_report_test.py`) and wired `cargo xtask health --check-coverage` into [`scripts/check-closeout.py`](../../scripts/check-closeout.py) (`--pre-push`), [`scripts/tests/check_closeout_test.py`](../../scripts/tests/check_closeout_test.py), and [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml).
- Codified the mandatory milestone-close health-metrics update and readiness-before-new-features policy (excluding `experimental/`) across [`docs/development-process.md`](../development-process.md), [`AGENTS.md`](../../AGENTS.md), [`scripts/records.py`](../../scripts/records.py) (`milestone review`/`close` stderr checklists), [`docs/readiness-rubric.md`](../readiness-rubric.md), [`docs/README.md`](../README.md), [`docs/milestones/0045-core-engine-rewrite-cuts-unified-seg-store.md`](../milestones/0045-core-engine-rewrite-cuts-unified-seg-store.md), and [`docs/roadmap.md`](../roadmap.md) (ordering `MS-0045` and `MS-0024` ahead of feature milestones).

