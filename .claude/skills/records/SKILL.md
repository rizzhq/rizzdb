---
name: records
description: Work with the project's milestones (MS-NNNN, docs/milestones/), issues (ISS-XXXX, docs/issues/) and decisions (ADR-NNNN, docs/adr/) — pick the next issue, start or close one, file a follow-up, write or amend an ADR, list or filter them. Use when choosing what to work on, when an issue starts or closes, and when a decision is made or changed.
---

# Milestones, issues and ADRs

Canonical rules live in `docs/development-process.md` (with directory schemas in
`docs/milestones/README.md`, `docs/issues/README.md`, `docs/adr/README.md`, and
`docs/roadmap.md`). IDs are `MS-NNNN`, `ISS-XXXX` (4-char lowercase Crockford Base32), and
`ADR-NNNN` everywhere; code comments cite decisions (`ADR-NNNN`) or rules, never `ISS-XXXX` or
`Phase N`.

## Commands (`scripts/records.py`)

```bash
scripts/records.py issue next                      # what to work on
scripts/records.py issue start ISS-XXXX            # planned -> in-progress (commit with first work)
scripts/records.py issue list [--milestone active] # open issues (`--all --status done` for closed)
scripts/records.py issue new "Title" --priority P1 --milestone MS-NNNN [--split-from ISS-XXXX]
scripts/records.py issue close ISS-XXXX            # sets done/closed + prints closeout reminders
scripts/records.py milestone list --all            # every milestone
scripts/records.py milestone review MS-NNNN        # active -> in-review (0 open issues; closeout gate & review)
scripts/records.py milestone close MS-NNNN         # active|in-review -> done/closed (0 open issues + ## Outcome)
scripts/records.py adr list                        # current decisions (`--all` adds superseded)
scripts/records.py adr new "Title" --issue ISS-XXXX [--proposed]
scripts/records.py adr amend ADR-NNNN --issue ISS-XXXX
scripts/records.py suggest ISS-XXXX "What happened, what it cost, what would avoid it"
scripts/records.py check                           # before every push (validates + drift notes)
```

## Quick workflow

1. **Pick & start:** `issue next`, then `issue start ISS-XXXX` committed with the first work. If
   behaviour or public API changes, add `## Behavior` and `## Tests` to the issue file before
   coding. Commit subjects end with `(ISS-XXXX)`.
2. **Decide:** For any lasting architectural, format, contract, API, or stack decision, run
   `adr new` (~30–60 lines, defaults to `accepted`) or `adr amend` in the same commit. Never
   rewrite an accepted ADR's body.
3. **Close:** Write `## Outcome`, run `issue close ISS-XXXX` (act on its closeout reminders),
   file follow-ups with `issue new --split-from`, update `README.md` if architecture/crates/API
   changed, run closeout checks (`AGENTS.md`), and include `Friction / suggestions:` in the report.
4. **Milestones:** At most one `active` or `in-review` milestone at a time. Keep `planned`
   milestones high-level (goal, rough design, scope); attaching issues ahead of time is optional
   and full issue breakdown + `## Exit criteria` + `## Protocol` happen at activation. When all
   issues of an `active` milestone are `done`, run `milestone review MS-NNNN` to enter the closeout
   gate & user review phase (`issue next` stops pulling planned milestone work); closing
   (`milestone close MS-NNNN`) waits for the user, and the next milestone starts in a fresh session.
