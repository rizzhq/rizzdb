---
id: ISS-0069
title: "The suggestion box triaged, one entry format, triage at issue close"
status: done
depends: []
created: 2026-12-04
closed: 2026-12-04
---

# ISS-0069 — The suggestion box triaged, one entry format, triage at issue close

## Goal

`docs/suggestions.md` held about 100 entries in two forms: a table with a Status column, then
dated list items with no status. 64 of the 67 table rows were `open`, and one list item was
ever accepted. Its header promised a triage at each issue close and linked a process section
that no longer said so. Many entries were done, obsolete (P3's tools, phase specs, scripts
since ported), duplicated (agents sharing a checkout: eleven entries), or not friction at all
but engine defects and features with no issue.

When the issue closes, every entry is triaged. The box holds only open process and tooling
entries in one form. Engine defects and ideas are issues. The process says who triages and
when, and `scripts/records.py check` checks the form.

## Outcome

Delivered as specified (2026-12-04):

- **Triage.** 13 entries stay open in the box, in a one-line form. Eight new issues were
  filed: ISS-0070 (`settle`), ISS-0071 (directory creation), ISS-0072 (real-time tests in the
  fast tier), ISS-0073 (SQL), ISS-0074 (`MIN`/`MAX`), ISS-0075 (insert-only regroup), ISS-0076
  (single-row commit latency) and ISS-0077 (coverage wait). Items were added to ISS-0013,
  ISS-0017 and ISS-0028. The rest were found done or dropped, each with its reason, in
  [archive/suggestions-2026-11.md](../archive/suggestions-2026-11.md), which keeps every
  entry as written. Checks made for the triage: the seed of
  `representations_load_after_crash` passes now; `rizzdb-bench` is out of the `ci` profile;
  `DeltaRoot` and the shell scripts are gone; no doctest compiles; the checkout is shallow.
- **One file, not a directory of records.** A directory like `docs/issues/` would make an
  entry a file with a front matter, an id and a status. That is the cost of filing an issue,
  and the box exists so that noting friction costs one line. A status per entry is also what
  went stale here. Anything that needs an id, a state and a history is an issue already. So
  the box stays one file that holds open entries only. A triaged entry is deleted, and the
  commit message says where it went.
- **Process.** `development-process.md` (the issue-close report proposes a disposition for
  each new entry; the user decides) and the `records` skill's close step say the same.
  `AGENTS.md` sends engine defects and ideas to issues. `scripts/records.py check` checks
  the open entries' form and their record references (`check_suggestions`, with a unit test).
- **Milestones of the new issues** (the user may move them): ISS-0070, ISS-0071 and ISS-0072
  were filed in MS-0009. ISS-0073 is in MS-0007. ISS-0074 to ISS-0077 are in MS-0008. ISS-0070
  (public `settle`) and ISS-0071 (a concurrent create returning `Ok` on a removed directory)
  are correctness defects. Placing them in a later milestone defers them, which is the
  user's decision. The user moved both to the active MS-0006 (2026-12-04).

Gate: `scripts/records.py check`, `scripts/tests/records_test.py`, `ruff` on the changed
scripts. Docs and scripts only: no Rust changed.
