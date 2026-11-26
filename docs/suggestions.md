# Suggestion box

Friction and improvement ideas noticed by agents while working: about the process, the tooling,
the instructions or the codebase. Append one dated line as soon as you notice something; do not
wait for a retro and do not fix it out of scope. The user triages the open entries at each phase
close ([process](development-process.md#delegation-and-the-users-checkpoints)); an entry is then
marked `accepted` (with where it went), `rejected` (with a reason) or stays `open`.

| Date | Phase | Suggestion | Status |
| --- | --- | --- | --- |
| 2026-11-26 | P3 / 28 | The Actions workflow has not run since 2026-11-14; start the full matrix by hand once the minutes return on 2026-12-01 and record the first result, including the fast job's duration on the hosted runner | open |
| 2026-11-26 | P3 / 28 | The loom command's filter `loom` also matches `bloom` tests, and the loom build is not warning-clean; give it an exact module filter and `-D warnings` | open |
| 2026-11-26 | P3 / 28 | `cargo test --doc --workspace` runs zero doctests; either add a compiling create/write/query/reopen example or drop the command from the checks | open |
| 2026-11-26 | P3 / 28 | ADR audit: ADR 0009 promises a validity bitmap and a mechanical Arrow conversion, the code has `Vec<bool>` validity; decide with P4's batch design (packed validity, or amend the ADR's claim) | open |
| 2026-11-26 | P3 / 28 | ADR audit: ADR 0011 decides a seeded deterministic executor for all simulation concurrency; none exists (tests call `Engine::maintain` or step manual executors). Decide in P3 Phase 30b, where the engine gets its own maintenance driver: build it, or supersede that decision | open |
| 2026-11-26 | P3 / 28 | ADR audit: later ADRs promised "an amendment note on acceptance" on earlier ones (0011, 0012, 0013, 0015, 0016, 0018, 0022, 0030) that was never written; a lint could check that every "amends ADR N" in a new ADR has a matching entry in ADR N | open |
| 2026-11-26 | P3 / 28 | The cloud environment has no `shellcheck`, and a session may not install it (`pip install shellcheck-py` is refused by the permission classifier). Add `shellcheck` (and keep `ruff`) to the environment's setup script so `scripts/check-scripts.sh` runs in full | open |
| 2026-11-26 | P3 / 28 | A stop hook asks to commit and push untracked files at every turn end, so a draft spec reaches `main` before its review; either the process says drafts are committed as `Draft`, or the hook ignores `docs/specs/*` in `Draft` | open |
| 2026-11-26 | P3 / 28 | The process asks for the full checks at every work item's done gate; on the 4-vCPU session host one full tier is about an hour, so the coordinator runs it once per review batch (on the commit that holds the batch and its fixes). Say so in the process, or state that per item is intended | open |
| 2026-11-26 | P3 / process | The process names review levels `high` and `ultra`; the `/code-review` skill has low, medium, high, xhigh, max. Row 84 maps `ultra` to `max`; rename the level in the process document | open |
| 2026-11-26 | P3 / 28 | `scripts.yml` installs `ruff` unpinned (`pip install ruff`), and ruff's default rule set changes between releases (0.16.9 locally flags `DTZ*`): pin the version in the workflow and in `AGENTS.md`'s setup line, or commit a `ruff.toml` that selects the rules, so a hosted run and a local run lint alike | open |
| 2026-11-26 | P3 / 28 | Agents share one working tree and its index: a path staged by `git mv` in one step rides along in the next `git commit` of other paths (it happened in `411992c`). Commit with `git commit <paths>` or check `git diff --cached --stat` before each commit; the AGENTS.md rule "add your files by path" does not cover renames already staged | open |
| 2026-11-26 | P3 / 29a | `scripts/check-scripts.sh` fails locally with ShellCheck 0.11.0 (`pip install shellcheck-py`) on `gce-startup.sh` (SC2046, SC2140), `check-disallowed.sh` and `fetch-refs.sh` (SC2164): pin the ShellCheck version the lint expects, or fix the findings, so a local run and the hosted one agree | open |
| 2026-11-26 | P3 / 28 | Note on the ruff-pinning row: `scripts.yml` now installs `pipx install ruff==0.16.9` (the version the local lint runs with); `AGENTS.md`'s setup line and the `check-scripts.sh` install hint still name no version, and the runner's preinstalled `shellcheck` may differ from the local 0.11.0 | open |
