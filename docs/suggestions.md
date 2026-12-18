# Suggestion box

Friction and improvement ideas noticed while working: in the process, the tooling, the tests, the
instructions, or small things in the code (a name, a doc, a test seam). Add an entry as soon as
you notice something (`scripts/records.py suggest ISS-XXXX "What happened, what it cost, what
would avoid it"`), and do not fix it outside your issue's scope.

What does not belong here: a defect, a missing feature or a performance idea for the engine.
File those as an issue (`scripts/records.py issue new`), with no milestone or with the one it
belongs to.

**Form.** One entry is one list item under `## Open
: the date, in parentheses the issue it was
found in (or what else gives the context), then the text. The text says what happened, what
it cost, and what would avoid it. It may wrap; indent continuation lines by two spaces.

```markdown
- 2026-12-04 (ISS-0069): What happened and what it cost; what would avoid it.
```

**Triage at milestone close**
([process](development-process.md#delegation-and-the-users-checkpoints)): each issue-close report
still includes a 1-line `Friction / suggestions:` line (entries added, or `none`), and
`scripts/records.py check` prints the current open count. Full triage runs at milestone close: the
coordinator proposes a disposition for each open entry (an issue, a change of the process or the
tooling, merging it with another entry, or dropping it with a reason), and the user decides. The
commit that applies the decisions deletes those entries and names in its message where each one
went. An entry that stays open stays here. The git history holds the closed entries, and the
entries up to the first triage are in [archive/suggestions-2026-11.md](archive/suggestions-2026-11.md).

## Open

- 2026-12-18 (ISS-hxy9): Push CI and --pre-push skip compiling rizzdb-bench integration tests (capture_bound, slow), so removing manifest.derived/DerivedWriter passed push CI and then broke nightly.yml; adding cargo test -p rizzdb-bench --no-run to --pre-push and ci.yml would catch bench test breakage before push.
- 2026-12-18 (ISS-hxy9): xtask count-lines fails with missing-file errors when tracked source files are deleted in the working tree before git rm, interrupting --pre-push; skipping deleted index entries or printing an explicit git rm hint would avoid unnecessary retries.
- 2026-12-18 (ISS-hxy9): Blackbox enospc only runs in nightly.yml (requires sudo mount tmpfs + psycopg), requiring multiple 15-min nightly round-trips to debug tight-disk recovery headroom; running a fast space-capped SimVfs ENOSPC recovery test in profile.ci would catch disk-headroom regressions locally and on push.
- 2026-12-18 (ISS-hxy9): In bench.yml ms40-close, ms40-aa exits 1 when noisy sync metrics (oltp/4a) exceed 10% even though the A/A run only calibrates ms40-ab --noise, and single-row fdatasync dml/dml_insert_row (~0.12 ms) varies 30-40% across identical builds; adding an A/A calibration mode that exits 0 and increasing dml_insert_row sample stability would eliminate false-red bench runs.
- 2026-12-18 (ISS-hxy9): Nightly closeout required four extra round-trips for concurrency/test-harness races not exercised in push CI (RowLockTable::wait_on_node holding its mutex across Clock::before_wait, HoldCheckpoint missing TaskName::Index, multi_writer_crash_loop missing post-halt SnapshotTooOld, and tests reading current_manifest before Engine::close); a targeted check for Clock::before_wait under lock and running 1 fast multi-writer crash seed in push CI would catch these earlier.
- 2026-12-18 (ISS-hxy9): Nightly build-artifacts job 50266062068 stalled for 30+ min in Build release-checked workspace nextest archive (normally 6-8 min) until manually cancelled; adding a tight timeout-minutes (e.g. 20 min) on build-artifacts would fail fast instead of hanging.
