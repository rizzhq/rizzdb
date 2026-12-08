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

**Triage at milestone close or ≥ 5 open entries**
([process](development-process.md#delegation-and-the-users-checkpoints)): each issue-close report
still includes a 1-line `Friction / suggestions:` line (entries added, or `none`), and
`scripts/records.py check` prints the current open count. Full triage runs at milestone close or
once 5 or more open entries accumulate (whichever comes first): the coordinator proposes a
disposition for each open entry (an issue, a change of the process or the tooling, merging it with
another entry, or dropping it with a reason), and the user decides. The commit that applies the
decisions deletes those entries and names in its message where each one went. An entry that stays
open stays here. The git history holds the closed entries, and the entries up to the first triage
are in [archive/suggestions-2026-11.md](archive/suggestions-2026-11.md).

## Open

- 2026-12-07 (process): MS-0017 is still active with zero open issues while MS-0014 work has already landed while still marked planned; closing MS-0017 and activating MS-0014 will make records.py issue next return the right queue again.
- 2026-12-07 (ISS-0166): process_kill_keeps_acknowledged_commits failed under full parallel nextest CPU load (0 recoveries loaded persisted representations across 20 10-150ms kill delays) and passed immediately in 4.3s when rerun with the same seed (2454167516836694479); marking process_kill with a nextest threads-required or longer checkpoint window would avoid spurious CI flakes
- 2026-12-08 (ISS-0175): json_path_operators_typed_extractors_cast_and_expr_group_by asserts OrderedIndex idx_cat without waiting for async CREATE INDEX readiness; flakes under CPU load in nextest, add wait_index_ready after CREATE INDEX
- 2026-12-08 (ISS-cath): rizzdb-lsm::tree::deep_trees_read_equal_the_model_and_settle failed release differentials once with depth >= 3 in 14/32 proptest cases and passed on rerun; fixing the proptest seed or raising case count would eliminate the statistical threshold flake
- 2026-12-08 (ISS-tcj1): Closeout release differentials (--workspace --release --profile differentials) compiles every workspace test binary in release mode even for crates with zero differential tests, costing ~7-10 min of rustc time on 2-vCPU VMs (vs ~2 min actual test run); scoping differentials in check-closeout.py / AGENTS.md to only crates containing differential tests (or caching release test artifacts) would cut closeout wait time substantially.
