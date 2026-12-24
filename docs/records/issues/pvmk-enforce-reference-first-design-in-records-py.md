---
id: IS-pvmk
title: "Enforce reference-first design in records.py, AGENTS.md, and docs/project/references.md"
status: done
priority: P1
depends: []
created: 2026-12-24
closed: 2026-12-24
---

# IS-pvmk — Enforce reference-first design in records.py, AGENTS.md, and docs/project/references.md

## Goal

Reference-first design was previously only prose in `AGENTS.md` and `docs/project/development-process.md`, making it easy for sessions working on query optimization, storage, or write-path performance to jump straight into ad-hoc heuristics instead of checking proven algorithms in `refs/`. Make reference-first design mechanically enforced in `scripts/records.py` (mirroring the existing `--no-adr` structural gate), verify cited `refs/` paths locally, update `docs/project/references.md` with verified algorithm pointers, and refresh `.claude/skills/records/SKILL.md` and the ADR template.

## Scope

- `scripts/records.py`:
  - Print a `reference-first:` reminder on `issue start IS-XXXX`.
  - Add `--no-refs REASON` to `issue close` and reject closing issues whose touched paths include core engine `crates/rizzdb-*/src/` files unless the issue or a linked ADR cites at least one verified `refs/<repo>/<path>` pointer (or `--no-refs "reason"` is passed for trivial/mechanical fixes).
  - Verify cited `refs/<repo>/<path>` pointers against locally cloned repos under `refs/` both in `issue close` and in `records.py check` for `in-progress` issues (skipping repos not cloned locally so CI without `refs/` stays green).
  - Include a `## References` section in new ADRs.
- `scripts/tests/records_test.py`: unit tests for citation extraction, `--no-refs` gating, linked ADR satisfaction, and broken local ref detection.
- `docs/project/references.md`, `AGENTS.md`, `docs/project/development-process.md`, `.claude/skills/records/SKILL.md`, `docs/records/adr/template.md`: add verified algorithm pointers (late materialization, JSON shredding, `PREWHERE`, eager/partial aggregation, limit-aware costing, per-index secondary index update skip) and align all workflow docs.

## Outcome

Delivered as specified:
- `scripts/records.py` now reminds on `issue start`, requires verified `refs/<repo>/<path>` citations (or `--no-refs REASON`) when closing issues touching `crates/rizzdb-{core,log,lsm,store,index,txn,sql,exec,query,server}/src/`, verifies local paths in `issue close` and `records.py check` (for `in-progress` issues), and emits `## References` on `adr new`.
- Added 5 new topic rows with verified `refs/` pointers in `docs/project/references.md`, tightened `AGENTS.md` and `docs/project/development-process.md`, updated `docs/records/adr/template.md`, and refreshed `.claude/skills/records/SKILL.md` (fixing stale `ISS-XXXX` / `docs/issues/` references).
- Verification: `scripts/check-scripts.py` (including `ruff`, `shellcheck`, and `scripts/tests/records_test.py`) and `scripts/records.py check` passed locally.
