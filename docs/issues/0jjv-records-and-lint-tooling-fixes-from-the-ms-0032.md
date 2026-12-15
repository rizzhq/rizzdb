---
id: ISS-0jjv
title: "Records and lint tooling fixes from the MS-0032 suggestion triage"
status: planned
priority: P2
depends: []
created: 2026-12-15
---

# ISS-0jjv — Records and lint tooling fixes from the MS-0032 suggestion triage

## Goal

Tooling friction logged during MS-0032, each costing a pre-push or CI round:
- `check-disallowed` fails code that cites an ADR before its file exists; the issue-work flow
  should say to run `scripts/records.py adr new` before the first citing comment.
- The `// whole-read:` marker must sit on the line above the call, but rustfmt keeps it above a
  method chain's first line: accept it anywhere in the enclosing statement.
- A `check-closeout.py` run killed by a worker restart leaves no trace in its log: write a final
  status line (or a heartbeat file).
- Records CI rejects a commit subject naming a planned issue, which nothing local catches: a
  `commit-msg` check or `records.py check` of the pending subject.
- `issue new --split-from` does not say the parent must be started before the split commit.
- The `xtask` fixtures test types its rule list as a fixed-length array: use a slice.
- Re-planning several milestones needs one `records.py` call per record: a batch form (e.g.
  `issue new --from plan.toml`).

From the MS-0036 suggestion triage:
- A new suite in `scripts/bench/gce_startup.py` needs its cases (and the `list` cases) added to
  `scripts/tests/fixtures/gce_startup_suites.json` by hand: add a recorder command.
- `scripts/bench/manifest.py` writes nothing while any bench VM is active, so a results commit
  cannot include its run's lines when the next run is queued: write the finished runs and skip
  the active one.
- An ADR that cites a sibling ADR of a later issue fails `check-disallowed`, and the number is
  known only after `adr new`: let `adr new --proposed` reserve the files of a milestone's ADRs
  up front (the process document states the manual rule meanwhile).

When this closes, each of these is fixed or explicitly declined in this issue's outcome.
