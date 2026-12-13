---
id: ISS-j2c4
title: "Add --goal-file to records.py issue new and --run watch mode to watch-ci.py"
status: planned
priority: P2
milestone: MS-0030
depends: [ISS-fs8r, ISS-3a3a]
created: 2026-12-13
---

# ISS-j2c4 — Add --goal-file to records.py issue new and --run watch mode to watch-ci.py

## Goal

Three workflow-tooling gaps fragment test execution, review filing, and milestone closeout:

1. `scripts/records.py issue new` cannot accept initial `## Goal` content, so filing multiple
   review issues requires creating placeholder files and patching each file separately. Add an
   optional `--goal-file <path>` (supporting `-` for stdin) flag with unit tests in
   `scripts/tests/records_test.py`.
2. `scripts/watch-ci.py` only watches push-triggered workflows for `HEAD`, so watching a
   ~15-minute `workflow_dispatch` `nightly.yml` run via `gh run watch` hits the 600 s command cap
   and requires manual restarts. Add a `--run <id>` (and/or `--nightly`) mode to
   `scripts/watch-ci.py` with clean non-polling status reporting and unit tests in
   `scripts/tests/watch_ci_test.py`.
3. Verification suites (`check-closeout.py`, `verify-pg-compat.py`, `verify-orm-compat.py`,
   `fuzz-smoke.py`, `crash-campaign.py`, `test-pg-drivers.py`) have separate ad-hoc entry points,
   and test/CI instructions are scattered across `AGENTS.md`, `docs/development-process.md`, and
   `docs/testing.md`. Expose a coherent tier/suite dispatch interface in
   `scripts/check-closeout.py`, and synchronize all living documentation and agent instructions
   (`AGENTS.md`, `docs/development-process.md`, `docs/testing.md`, and `README.md` where relevant)
   so every command, tier boundary, workflow trigger, and closeout rule matches the new
   architecture with zero stale or duplicate commands.
