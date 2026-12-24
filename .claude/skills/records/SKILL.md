---
name: records
description: Work with the project's milestones (MS-NNNN, docs/records/milestones/), issues (IS-XXXX, docs/records/issues/) and decisions (ADR-NNNN, docs/records/adr/) — pick the next issue, start or close one, file a follow-up, write or amend an ADR, list or filter them. Use when choosing what to work on, when an issue starts or closes, and when a decision is made or changed.
---

# Milestones, issues and ADRs

Canonical rules live in `docs/project/development-process.md` (with directory schemas in
`docs/records/milestones/README.md`, `docs/records/issues/README.md`, `docs/records/adr/README.md`,
and `docs/project/roadmap.md`). IDs are `MS-NNNN`, `IS-XXXX` (4-char lowercase Crockford Base32),
and `ADR-NNNN` everywhere; code comments cite decisions (`ADR-NNNN`) or rules, never `IS-XXXX` or
`Phase N`.

## Commands (`scripts/records.py`)

```bash
scripts/records.py issue next                      # what to work on
scripts/records.py issue start IS-XXXX             # planned -> in-progress (commit with first work)
scripts/records.py issue list [--milestone active] # open issues (`--all --status done` for closed)
scripts/records.py issue new "Title" --priority P1 --milestone MS-NNNN [--split-from IS-XXXX]
scripts/records.py issue close IS-XXXX [--no-adr REASON] [--no-refs REASON]
                                                   # sets done/closed + enforces ADR/refs gates
scripts/records.py milestone list --all            # every milestone
scripts/records.py milestone review MS-NNNN        # active -> in-review (0 open issues; closeout gate & review)
scripts/records.py milestone close MS-NNNN         # active|in-review -> done/closed (0 open issues + ## Outcome)
scripts/records.py adr list                        # current decisions (`--all` adds superseded)
scripts/records.py adr new "Title" --issue IS-XXXX [--proposed]
scripts/records.py adr amend ADR-NNNN --issue IS-XXXX
scripts/records.py suggest IS-XXXX "What happened, what it cost, what would avoid it"
scripts/records.py check                           # before every push (validates + drift notes)
```

## Quick workflow

1. **Pick, study references & start:** `issue next`, then `issue start IS-XXXX` committed with the
   first work. For any non-trivial engine, planner, storage, or performance change, study 2–3
   relevant engines in `refs/` (`docs/project/references.md`) first and cite verified
   `refs/<repo>/<path>` pointers under `## References`. If behaviour or public API changes, add
   `## Behavior` and `## Tests` to the issue file before coding. Commit subjects end with
   `(IS-XXXX)`.
2. **Decide:** For any lasting architectural, format, contract, API, or stack decision, run
   `adr new` (~30–60 lines, defaults to `accepted`) or `adr amend` in the same commit. Never
   rewrite an accepted ADR's body.
3. **Close:** Write `## Outcome`, run `issue close IS-XXXX` (enforces ADR coverage on structural
   paths and verified `refs/` citations on engine `src/` paths; pass `--no-adr` / `--no-refs` with
   a reason only when genuinely exempt), file follow-ups with `issue new --split-from`, update
   `README.md` if architecture/crates/API changed, run closeout checks (`AGENTS.md`), and include
   `Friction / suggestions:` in the close report.
4. **Milestones:** At most one `active` or `in-review` milestone at a time. Keep `planned`
   milestones high-level (goal, rough design, scope); attaching issues ahead of time is optional
   and full issue breakdown + `## Exit criteria` + `## Protocol` happen at activation. When all
   issues of an `active` milestone are `done`, run `milestone review MS-NNNN` to enter the closeout
   gate & user review phase (`issue next` stops pulling planned milestone work); closing
   (`milestone close MS-NNNN`) waits for the user, and the next milestone starts in a fresh session.
