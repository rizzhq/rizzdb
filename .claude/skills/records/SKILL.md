---
name: records
description: Work with the project's milestones (MS-NNNN, docs/milestones/), issues (ISS-NNNN, docs/issues/) and decisions (ADR-NNNN, docs/adr/) — pick the next issue, start or close one, file a follow-up, write or amend an ADR, list or filter them. Use when choosing what to work on, when an issue starts or closes, and when a decision is made or changed.
---

# Milestones, issues and ADRs

All three are records: one file `NNNN-<slug>.md`, state in a YAML-like front matter, heading
`# <ID> — <title>`. IDs are written `MS-NNNN`, `ISS-NNNN` and `ADR-NNNN` everywhere (prose, comments,
front matter, commit subjects). Rules: `docs/milestones/README.md`, `docs/issues/README.md`,
`docs/adr/README.md`; the direction: `docs/roadmap.md`.

## Commands (`scripts/records.py`)

```bash
scripts/records.py issue next                      # what to work on
scripts/records.py issue start ISS-0045            # planned -> in-progress (commit with the first work)
scripts/records.py issue list                      # open issues by status, priority, id
scripts/records.py issue list --milestone active   # the active milestone's issues
scripts/records.py milestone list --all            # every milestone
scripts/records.py issue list --all --status done  # what was done
scripts/records.py adr list                        # current decisions (`--all` adds superseded)
scripts/records.py issue new "Title" --priority P1 --milestone MS-0006 --split-from ISS-0044
scripts/records.py adr new "Title"
scripts/records.py check                           # before every push
```

Read a record's file for its text; grep the front matter for anything the list does not show
(`grep -l '^adrs:.*ADR-0043' docs/issues/*.md`).

## Pick the next issue

`scripts/records.py issue next`: the issue in progress, else a P0 issue (any milestone or
none), else the highest priority (then the lowest id) planned issue of the active milestone;
only one whose `depends` are all done. Do not pick from another milestone unless the user says
so; ask when the active milestone has no open issue.

P0 is urgent work outside the milestone order: a data-safety, liveness or resource-bound
defect, a public API defect, a blocker of the work. File it with `--priority P0` and no
milestone unless it belongs to one, and name it in the next issue-close report; filing such a
defect below P0 is deferring it and needs the user (`docs/issues/README.md`).

## Start an issue

`scripts/records.py issue start ISS-NNNN` (sets `status: in-progress`; it names any other issue
in progress, which may be another session's: ask before taking a second one), and commit that
with the first work, a probe or a measurement included. Another session reads the status to see
the issue is taken; `records.py check` refuses a commit whose subject ends with a planned
issue's id, and an open issue whose `## Goal` is still `issue new`'s placeholder text, so write
the goal before committing a new issue. If the issue changes behaviour
or public API, write `## Behavior` and `## Tests` into its file before the code: that is its
spec. Commit subjects end with `(ISS-NNNN)`.

An engine change helps every user, not a measurement: its spec names the class of workloads
with the cost (not the demo's or a benchmark's query), its tests include data other than the
measured case, and it is on by default; no special case for one query, schema or dataset and no
default tuned to one deployment (`docs/development-process.md#measurements`).

## Close an issue

In the closing commit: `status: done`, `closed: <date>`, a `## Outcome` (delivered as
specified or what differed; measurements before and after with their protocol; the gate the
claim rests on), each follow-up filed with `issue new` (`--split-from` this issue), and
`README.md` updated if architecture, crates or public capabilities changed. Then the full
checks of `AGENTS.md` and a short report to the user. The report lists the entries added to
`docs/suggestions.md` since the last close, each with a proposed disposition. Apply the user's
decisions in one commit that deletes the decided entries and names where each one went.

An issue is one deliverable with a checkable goal: split a list of loosely related items into
several issues.

## Milestones

One milestone is `active`. Its exit criteria and protocol are set before the work and approved
by the user; changing or dropping a criterion is the user's decision. When the criteria look
met, measure them by the protocol, write `## Outcome` and ask the user: a milestone close and
the choice of the next active one wait for the user (then update `docs/roadmap.md`).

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
