---
id: ISS-ckp5
title: "Development process retrospective: streamline workflow, fix ADR friction, and prune low-value ceremony"
status: done
priority: P1
milestone: MS-0018
depends: []
created: 2026-12-08
closed: 2026-12-09
---

# ISS-ckp5 — Development process retrospective: streamline workflow, fix ADR friction, and prune low-value ceremony

## Goal

During the intensive sprint (`MS-0014`, `MS-0017`, and ~25 follow-up issues), several process
friction points showed up:
- **ADR gaps:** Significant format and architectural changes sometimes landed without an ADR and
  had to be backfilled later — we should diagnose *why* (unclear trigger, friction in the workflow,
  too many rules scattered across `AGENTS.md`, `docs/development-process.md`, and `.claude/skills/`,
  or lack of lightweight reminders).
- **Milestone / issue bookkeeping drift:** Work continued across ~25 ad-hoc issues while `MS-0017`
  remained `active` with 0 open issues and `MS-0014` remained `planned` with 11/11 `done`.
- **Ceremony & rule bloat:** Evaluate every rule, checklist item, skill, script, and closeout step
  in `AGENTS.md`, `docs/development-process.md`, `.claude/skills/`, `scripts/records.py`, and
  `tools/xtask` — identify what actually caught bugs or helped coordination vs. what only added
  friction and time without proportional value.

When this issue closes:
- A concise retrospective identifies concrete root causes (ADR misses, bookkeeping drift, slow
  loops, low-value ceremony) and proposes specific removals and simplifications for user approval.
- Approved updates are applied to `AGENTS.md`, `docs/development-process.md`, `.claude/skills/`,
  and `scripts/records.py` / `tools/xtask` — deleting rules, checks, or docs that no longer earn
  their keep and making the high-value ones (like timely ADRs and fast verification) effortless.

## Outcome

Completed the retrospective and applied all five user-approved simplifications (`P1`–`P5`, `P3A`):

1. **`scripts/records.py` ADR & milestone hygiene (`P1`):**
   - Fixed `working_paths()` to pass `fallback_head=False` to `unpushed_commits()` so
     `issue close` inspects only unpushed commits (`origin/main..HEAD`) and working-tree files
     instead of falsely flagging files from the previous pushed commit `HEAD`.
   - Defaulted `adr new` to `status: accepted` (pass `--proposed` for a draft) and added
     `check_adr_placeholders()` so unfilled ADR/amendment templates fail `records.py check`.
   - Added `scripts/records.py adr amend ADR-NNNN --issue ISS-XXXX[,...]` to append a dated
     `### YYYY-MM-DD, ISS-XXXX` stub under `## Amendments` and cross-link ADR `issues:` and
     issue `adrs:` front matter in one command.
   - Expanded `STRUCTURAL_HINTS` to cover `crates/rizzdb/src/lib.rs`, `/manifest.rs`,
     `crates/rizzdb-query/src/sql/`, and `.github/workflows/`.
   - Added non-blocking `milestone_notes()` in `records.py check` and `issue close` warning when
     an active milestone has 0 open issues or a planned milestone has all issues done.
   - Backfilled `issues: [ISS-0167, ISS-0168, ISS-0169]` on `ADR-0049` and `adrs: [ADR-0049]` on
     `ISS-0167`–`ISS-0169`. Added 4 unit test methods in `scripts/tests/records_test.py` (22 tests
     total).
2. **Process doc consolidation (`P2`):**
   - Streamlined `AGENTS.md` (121 → 90 lines) and `.claude/skills/records/SKILL.md` (105 → 45
     lines) to point to `docs/development-process.md` as the single source of truth instead of
     duplicating process prose across 5 files.
   - Updated `docs/development-process.md` and `docs/adr/README.md` for `adr new`/`adr amend`,
     milestone-drift notes, and scoped `crash-campaign.py` at issue close to durability/recovery
     changes.
3. **Removed obsolete P3 move/MIR scripts (`P3A`):**
   - Deleted `scripts/check-move.py` (3,068 LOC), `scripts/check_mir.py` (2,089 LOC), and
     `scripts/tests/check_move_test.py` (1,361 LOC) — **-6,518 LOC** removed.
   - Removed their self-tests from `scripts/check-scripts.py` (local runtime dropped from ~170 s
     to ~43 s) and dropped the unnecessary `rustup toolchain install` step from
     `.github/workflows/scripts.yml`. Updated `AGENTS.md`, `MS-0018`, and `ISS-92d3`.
4. **Silenced `clippy.toml` `rand 0.9` config warnings (`P4`):**
   - Added `allow-invalid = true` to the three `rand 0.9` entries in `clippy.toml`; workspace
     `cargo clippy` now emits 0 warnings while `tests/fixtures/disallowed` still enforces 27/27.
   - Resolved and removed the corresponding entry from `docs/suggestions.md` (0 open).
5. **Removed historical `removed` lint rule (`P5`):**
   - Removed the obsolete ADR-0035 `ProjectionDef` `removed_uses` rule and
     `tests/fixtures/removed/` from `tools/xtask/src/lint.rs`; cached `cargo xtask
     check-disallowed` dropped further from 3.68 s to **2.57 s**.

### Verification gate

Local checks passed: `CHECK_SCRIPTS_SKIP_SHELLCHECK=1 scripts/check-scripts.py` (39 Python files,
all 15 test suites incl. 22/22 in `records_test.py`; shellcheck not run locally, covered by CI
`scripts.yml`), `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`
(0 warnings), `cargo clippy --workspace --lib --bins -- -D warnings` (0 warnings),
`XTASK_NO_CACHE=1 cargo xtask check-disallowed` (27/27 fixture flagged, 11/11 rules), cached
`cargo xtask check-disallowed` (2.57 s), `cargo nextest run -p xtask` (17/17), and
`scripts/records.py check` (277 ok, 0 open suggestions). Hosted `CI`, `Scripts`, and `Records`
verified on push.


