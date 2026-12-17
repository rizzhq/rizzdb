---
id: ISS-0jjv
title: "Records and lint tooling fixes from the MS-0032 suggestion triage"
status: done
priority: P2
depends: []
created: 2026-12-15
closed: 2026-12-17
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

## Outcome

Each item, fixed or declined:

1. **Fixed (docs).** `docs/development-process.md`: an ADR or code comment cites only ADRs that
   exist (`check-disallowed` refuses the others), so run `adr new` before the first citing
   comment.
2. **Fixed.** `// whole-read:` is accepted on the call's line, the line above it, or anywhere
   from the line above its statement's first line, so rustfmt's placement above a method
   chain works. A marker above a different statement still does not count (fixture: 4/4).
3. **Fixed.** `check-closeout.py` records its current step in `target/check-closeout.status`.
   On SIGTERM or Ctrl-C it prints `INTERRUPTED [i/n] <step>`, and the next run prints a note
   when the previous one stopped mid-step without finishing (its pid gone, a zombie or reused).
   Checked by killing a run with `-9` and stopping one with SIGTERM. The script's line cap in
   its test went from 350 to 400 for this.
4. **Already fixed.** `records.py check`, which pre-push runs, checks the unpushed commits'
   subjects against planned issues (`check_commits`), so a push no longer meets this in CI first.
5. **Fixed.** `issue new --split-from` prints the `issue start` command when the parent is still
   planned.
6. **Fixed.** The xtask fixtures test lists its cases as a slice.
7. **Declined.** A batch `issue new --from plan.toml` is rarely needed; a short loop over
   `records.py issue new` does the same.
8. **Already fixed** in ISS-0jtj: `python3 scripts/tests/gce_startup_suites_test.py record SUITE`.
9. **Fixed.** `scripts/bench/manifest.py` skips and names the runs an active VM is writing and
   writes the finished ones. It still writes nothing if a VM starts writing a fetched run during
   the fetches, or a fetched run disappears. A run started meanwhile is left for the next manifest.
10. **Fixed.** `adr new --issue ISS-later --proposed` reserves an ADR. `records.py check` lets
    a `proposed` ADR keep the template's text while one of its issues is open, and refuses it
    once they are all done. The process document names this way to cite a later issue's ADR.
