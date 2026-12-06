# Suggestion box

Friction and improvement ideas noticed while working: in the process, the tooling, the
instructions, or small things in the code (a name, a doc, a test seam). Add an entry as soon as
you notice something, and do not fix it outside your issue's scope.

What does not belong here: a defect, a missing feature or a performance idea for the engine.
File those as an issue (`scripts/records.py issue new`), with no milestone or with the one it
belongs to.

**Form.** One entry is one list item under `## Open`
: the date, in parentheses the issue it was
found in (or what else gives the context), then the text. The text says what happened, what
it cost, and what would avoid it. It may wrap; indent continuation lines by two spaces.

```markdown
- 2026-12-04 (ISS-0069): What happened and what it cost; what would avoid it.
```

**Triage at each issue close** ([process](development-process.md#delegation-and-the-users-checkpoints)):
the coordinator's close report lists the entries added since the last close, with a proposed
disposition for each: an issue, a change of the process or the tooling, merging it with
another entry, or dropping it with a reason. The user decides. The commit that applies the
decisions deletes those entries and names in its message where each one went. An entry that
stays open stays here. The git history holds the closed entries, and the entries up to the
first triage are in [archive/suggestions-2026-11.md](archive/suggestions-2026-11.md).

## Open
