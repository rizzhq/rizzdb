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

- 2026-12-12 (MS-0026 independent assessment): The pg-compat log for Nightly 48927548369 shows PostgreSQL 18.7 despite the PostgreSQL 16 exit criterion. Auto-discovery picked an installed major, so local verification required an explicit --pg-bin. Pin 16 in CI and check server_version_num before running the suite.
- 2026-12-12 (independent assessment): On this 2-vCPU cloud workspace the Rust tools in /workspace/.nexdb-tools were off PATH and the default uv cache was read-only. Running uncapped CI tests alongside recovery tests also hit the 5 s timeout for full_equality_is_the_tuple, which passed in 1.65 s on a separate run. Document the tool paths, writable cache and push repetition limits in the cloud setup.
