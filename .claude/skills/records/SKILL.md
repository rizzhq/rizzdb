---
name: records
description: Work with the project's issues (ISS-NNNN, docs/issues/) and decisions (ADR-NNNN, docs/adr/) — pick the next issue, start or close one, file a follow-up, write or amend an ADR, list or filter them. Use when choosing what to work on, when an issue starts or closes, and when a decision is made or changed.
---

# Issues and ADRs

Both are records: one file `NNNN-<slug>.md`, state in a YAML-like front matter, heading
`# <ID> — <title>`. IDs are written `ISS-NNNN` and `ADR-NNNN` everywhere (prose, comments,
front matter, commit subjects). Rules: `docs/issues/README.md`, `docs/adr/README.md`; strategy
(milestones): `docs/roadmap.md`.

## Commands (`scripts/records.py`)

```bash
scripts/records.py issue list                      # open issues by status, priority, id
scripts/records.py issue list --milestone demo     # the current milestone's issues
scripts/records.py issue list --all --status done  # what was done
scripts/records.py adr list                        # current decisions (`--all` adds superseded)
scripts/records.py issue new "Title" --priority P1 --milestone demo --split-from ISS-0044
scripts/records.py adr new "Title"
scripts/records.py check                           # before every push
```

Read a record's file for its text; grep the front matter for anything the list does not show
(`grep -l '^milestone: demo' docs/issues/*.md`).

## Pick the next issue

1. An issue with `status: in-progress` is continued first.
2. Else take the highest priority (then the lowest id) of the roadmap's milestone under
   **Now**, whose `depends` are all done. Do not pick from another milestone unless the user
   says so; ask when the current milestone has no open issue.

## Start an issue

Set `status: in-progress` and commit that with the first work. If the issue changes behaviour
or public API, write `## Behavior` and `## Tests` into its file before the code: that is its
spec. Commit subjects end with `(ISS-NNNN)`.

## Close an issue

In the closing commit: `status: done`, `closed: <date>`, a `## Outcome` (delivered as
specified or what differed; measurements before and after with their protocol; the gate the
claim rests on), each follow-up filed with `issue new` (`--split-from` this issue), and
`README.md` updated if architecture, crates or public capabilities changed. Then the full
checks of `AGENTS.md` and a short report to the user.

An issue is one deliverable with a checkable goal: split a list of loosely related items into
several issues.

## Decisions

Write an ADR (`adr new`, then fill Context, Decision, Alternatives, Consequences) for a decision
that would be painful to reverse; set `issues: [ISS-NNNN]` and `status: accepted` when accepted.
An accepted ADR's body is never rewritten: a change is a dated entry under `## Amendments`
(`### YYYY-MM-DD, ISS-NNNN`) plus `amended-by`/`superseded-in-part-by` in its front matter when
another ADR makes it; a reversal is a new ADR and `status: superseded`, `superseded-by` in the
old one.

## Code comments

Cite the decision (`ADR-0034 decision 5`) or the rule (`G7`), not the issue or phase that wrote
the code: `cargo xtask check-disallowed` refuses new `ISS-NNNN` and `Phase N` references in
`crates/` and `tests/`, references to records that do not exist, and the old forms
(`ADR 0034`, `` `#45` ``).
