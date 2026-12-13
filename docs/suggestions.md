# Suggestion box

Friction and improvement ideas noticed while working: in the process, the tooling, the tests, the
instructions, or small things in the code (a name, a doc, a test seam). Add an entry as soon as
you notice something (`scripts/records.py suggest ISS-XXXX "What happened, what it cost, what
would avoid it"`), and do not fix it outside your issue's scope.

What does not belong here: a defect, a missing feature or a performance idea for the engine.
File those as an issue (`scripts/records.py issue new`), with no milestone or with the one it
belongs to.

**Form.** One entry is one list item under `## Open`: the date, in parentheses the issue it was
found in (or what else gives the context), then the text. The text says what happened, what
it cost, and what would avoid it. It may wrap; indent continuation lines by two spaces.

```markdown
- 2026-12-04 (ISS-0069): What happened and what it cost; what would avoid it.
```

**Triage at milestone close**
([process](development-process.md#delegation-and-the-users-checkpoints)): each issue-close report
still includes a 1-line `Friction / suggestions:` line (entries added, or `none`), and
`scripts/records.py check` prints the current open count. Full triage runs at milestone close: the
coordinator proposes a disposition for each open entry (an issue, a change of the process or the
tooling, merging it with another entry, or dropping it with a reason), and the user decides. The
commit that applies the decisions deletes those entries and names in its message where each one
went. An entry that stays open stays here. The git history holds the closed entries, and the
entries up to the first triage are in [archive/suggestions-2026-11.md](archive/suggestions-2026-11.md).

## Open

- 2026-12-12 (review-2026-12-12-claude): records.py issue new cannot take the Goal text, so filing five review P0s meant creating placeholders and patching each file by script; an optional --goal-file (or stdin) would make review filing one step.
- 2026-12-13 (ISS-039y): async_crash_loops_recover_a_prefix_* prints a RIZZDB_SEED= reproduce command for failures inside its untargeted crash_loop_durability loop, but setting RIZZDB_SEED skips that loop (if seed::env_seed().is_none()) and only runs crash_loop_targeted, so the printed command silently passes; honor RIZZDB_SEED in the failing branch or print a working selector/seed.
- 2026-12-13 (ISS-039y): Closeout nightly.yml (full, storage-column, lsm-tiny, differentials) took four ~15-minute CI round-trips to surface release-checked/column/slow-crash regressions (SWAR borrow, re-entrant gc, reopened unique fence, timeout vs memory-cap race) that neither push CI nor --fast runs; add a fast release-checked column/crash smoke or per-domain nightly-subset target to catch these before milestone close.
- 2026-12-13 (ISS-039y): Warm scripts/check-closeout.py --pre-push now takes ~94s (budget <= 75s) with 18 tests in [profile.ci] >= 1.0s (mostly rizzdb-demo-shop::suite and rizzdb::suite at 1.2-1.7s), slowing every fix-push cycle; trim fixtures or move heavy tests to slow/diff.
- 2026-12-13 (ISS-039y): scripts/watch-ci.py only tracks push workflows, so watching a ~15-minute workflow_dispatch nightly.yml run via gh run watch hits the 600s command cap and requires manual restarts; add a --run ID (or --nightly) mode to watch-ci.py.
