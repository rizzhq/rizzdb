---
id: IS-f7bj
title: "Move reference-first check from issue close to milestone activation"
status: done
priority: P2
depends: []
created: 2026-12-25
closed: 2026-12-25
---

# IS-f7bj — Move reference-first check from issue close to milestone activation

## Goal

Replace the ex-post per-issue `issue close` reference-citation gate (`--no-refs`,
`refs/` path parsing, and `issue start` stderr reminder) with a leaner ex-ante
design check:
- `scripts/records.py check` requires `## References` on `active` and `in-review`
  milestones (alongside `## Exit criteria` and `## Protocol`), so reference
  engines are studied upfront when design and exit criteria are finalized.
- `milestone new`, `issue new`, and `adr new` templates all include a
  `## References` section.
- Living process docs (`AGENTS.md`, `docs/project/development-process.md`,
  `docs/records/milestones/README.md`, `.claude/skills/records/SKILL.md`) match
  the simplified workflow.

## References

n/a (process and tooling simplification in `scripts/records.py` and docs).

## Outcome

- Simplified `scripts/records.py`: removed `--no-refs`, `check_ref_citations`,
  `_is_engine_src_path`, `REF_PATH_RE`, and the `issue start` reminder; added
  `## References` to required sections on `active`/`in-review` milestones and to
  `milestone new` and `issue new` templates (matching `adr new`).
- Updated `scripts/tests/records_test.py` to test template generation for
  `milestone`/`issue`/`adr` and active vs planned milestone `## References`
  enforcement.
- Updated `AGENTS.md`, `docs/project/development-process.md`,
  `docs/records/milestones/README.md`, and `.claude/skills/records/SKILL.md`.
- Verified with `scripts/check-scripts.py` and `scripts/records.py check`.
