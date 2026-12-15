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

- 2026-12-15 (ISS-pygb): A new bench suite in scripts/bench/gce_startup.py needs its cases added by hand to scripts/tests/fixtures/gce_startup_suites.json (also the 'list' cases); there is no recorder command, so each new suite costs a failing test and a scratch script.
- 2026-12-15 (ISS-pygb): The milestone protocol names 'rizzdb-sqlbench' as a suite, but the repository holds no sqlbench query plan (only scripts/bench/compare/compare.py uses the binary); a prototype cannot be measured 'on rizzdb-sqlbench' without choosing queries itself.
- 2026-12-15 (ISS-pygb): scripts/bench/manifest.py refuses to write while any bench VM is active, so with two runs queued back to back the first run's results commit cannot include its runs.tsv lines.
- 2026-12-15 (ISS-7zqe): An ADR cannot cite a sibling ADR that a later issue of the same milestone will create: check-disallowed rejects the not-yet-existing ADR number, and the number is only known after 'adr new'. Pushed once with the dangling reference because the commit command did not stop on the failed pre-push check; fixed in a follow-up commit.
- 2026-12-15 (ISS-jcnp): docs/postgresql-compatibility.md said locking reads are rejected with 0A000 while the parser returns 42601; no test ties the SQLSTATEs named in that document to the server's answers.
- 2026-12-15 (ISS-jcnp): The milestone protocol lists four benchmark suites for every measurement; a prototype of one component runs through one of them at most (bitmap: fts-probe facets and the e-shop facet operation, which is in 'eshop', not 'eshop-analytics'), so the criterion 'by the protocol' cannot be met literally.
