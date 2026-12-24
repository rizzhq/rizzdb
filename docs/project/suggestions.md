# Suggestion box

Friction and improvement ideas noticed while working: in the process, the tooling, the tests, the
instructions, or small things in the code (a name, a doc, a test seam). Add an entry as soon as
you notice something (`scripts/records.py suggest IS-XXXX "What happened, what it cost, what
would avoid it"`), and do not fix it outside your issue's scope.

What does not belong here: a defect, a missing feature or a performance idea for the engine.
File those as an issue (`scripts/records.py issue new`), with no milestone or with the one it
belongs to.

**Form.** One entry is one list item under `## Open`: the date, in parentheses the issue it was
found in (or what else gives the context), then the text. The text says what happened, what
it cost, and what would avoid it. It may wrap; indent continuation lines by two spaces.

```markdown
- 2026-12-04 (IS-0069): What happened and what it cost; what would avoid it.
```

**Triage at milestone close**
([process](development-process.md#delegation-and-the-users-checkpoints)): each issue-close report
still includes a 1-line `Friction / suggestions:` line (entries added, or `none`), and
`scripts/records.py check` prints the current open count. Full triage runs at milestone close: the
coordinator proposes a disposition for each open entry (an issue, a change of the process or the
tooling, merging it with another entry, or dropping it with a reason), and the user decides. The
commit that applies the decisions deletes those entries and names in its message where each one
went. An entry that stays open stays here. The git history holds the closed entries, and the
entries up to the first triage are in [archive/suggestions-2026-11.md](../records/archive/suggestions-2026-11.md).

## Open

- 2026-12-24 (IS-t8rd): check-closeout.py --pre-push does not run check_closeout_test.py, so adding a new integration test target (pgwire_decoupled) broke scripts.yml without failing --pre-push locally.
- 2026-12-24 (IS-xsxs): rizzdb-sqlbench load only records an aggregate 'after' phase duration in JSON instead of per-DDL-statement timings (unlike catalog_bench.py's postgres runner), forcing manual local probes to see per-index build times on GCE runs; recording per-statement 'after_statements_s' in sqlbench load JSON would surface per-index breakdowns automatically.
