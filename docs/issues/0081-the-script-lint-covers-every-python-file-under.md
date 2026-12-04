---
id: ISS-0081
title: "The script lint covers every Python file under scripts/"
status: done
depends: []
created: 2026-12-04
closed: 2026-12-04
---

# ISS-0081 — The script lint covers every Python file under scripts/

## Goal

`scripts/check-scripts.py` (per push to `scripts/`, CI `scripts.yml`) ran `ruff` and
`py_compile` only on `scripts/*.py`, `scripts/bench/*.py`, `scripts/tests/*.py` and the
gateway. So `scripts/bench/cloudrun-job/bench.py` (ISS-0067) was never linted, and it carried
a FURB122 finding under the pinned ruff 0.16.9 while CI stayed green. Any new directory under
`scripts/` drops out of the lint the same way, and nothing says so.

Also, ISS-0079's commit check refused a commit that only files an issue (`bcfd30b`, which
filed ISS-0080 and named it in the subject): the issue is `planned` by design there. A
suggestion-box entry of 2026-12-04 reported it.

When the issue closes, every Python file under `scripts/` is linted, and filing or planning an
issue in a commit named after it passes the records check.

## Outcome

Delivered (2026-12-04):

- `check-scripts.py` lints and byte-compiles `scripts/**/*.py` at any depth (32 files, up
  from 31). Run against the old `bench.py`, it now fails with FURB122. `bench.py` is fixed
  (`out.writelines`).
- `records.py`'s `check_commits` takes each commit's changed paths. A commit that changes
  nothing but issue files, the named issue's among them, files or plans that issue and is
  not refused. A probe or any other path still is. Unit test cases: filing, planning two
  issues, a doc-only commit (refused), a probe (refused).
- The suggestion-box entry about it is removed: it went to this issue.

Gate: `scripts/check-scripts.py` (shellcheck not run), `scripts/records.py check`.
