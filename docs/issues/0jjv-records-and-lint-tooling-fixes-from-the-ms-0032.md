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
When this closes, each of these is fixed or explicitly declined in this issue's outcome.
