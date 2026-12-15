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

- 2026-12-15 (ISS-6vzw): cargo xtask count-lines failed on main at activation (crates/rizzdb-txn/src/sim_history_tests.rs not in TEST_FILES): no CI job runs count-lines, so a new *_tests.rs file breaks the line count silently until a milestone needs it. Running count-lines (or its classification check) in push ci.yml's xtask step would catch it at the commit that adds the file.
- 2026-12-15 (ISS-d0dh): A command that chains scripts/check-closeout.py --pre-push with git commit/push through ';' instead of '&&' pushed a commit that failed clippy (ca5be25 fixed it); a documented one-liner that gates commit and push on pre-push would prevent it.
- 2026-12-15 (ISS-d0dh): watch-ci.py with no argument watches HEAD; after a docs-only commit (only Records runs) it reports success while the parent code commit's CI is still running; it could follow the newest commit with code workflows, or warn when HEAD triggers only path-filtered workflows.
- 2026-12-15 (ISS-d0dh): A crate-dependency change (rizzdb-exec gaining rizzdb-txn) made check-closeout.py's STORAGE_CRATES stale, but only scripts/check-scripts.py notices and it runs on pushes touching scripts/, so the push that changed the DAG passed and the gap surfaced a commit later; the pre-push matrix could run the workspace-metadata consistency test whenever a Cargo.toml changes.
- 2026-12-15 (ISS-d0dh): scripts/check-closeout.py sits at its 350-line cap (check_closeout_test.py): reporting the engine differential's compared count had to fit in the 5 lines left, so the next closeout addition needs the cap raised or the script split.
- 2026-12-15 (ISS-d0dh): scripts/bench/gce_startup.py runs the real VM setup (mkfs.ext4 on the local NVMe device, gcloud instance delete) when called with a suite name but without RIZZDB_SUITE_DRY=1, e.g. 'gce_startup.py list' on a devbox; it should refuse to run outside a GCE VM (metadata server absent) unless explicitly forced.
- 2026-12-15 (ISS-d0dh): bench-smoke at full scale cannot settle a 10% gate on sub-0.1 ms metrics from one run: the bench host's A/A half of engine-ab moves dml_insert_row and dml_update_point by up to 16% and pure_bitmap_facets by 10% with identical code, and four A/B runs gave fts_update_docs +0.6% to +68%. More rounds or repeats per metric (or a per-metric noise floor from the A/A half) would make the verdict mechanical.
- 2026-12-15 (ISS-d0dh): Host-only regressions have no profiler path: oltp/2d is +12-16% on the bench host in four runs while a devbox shows the new path with 10% fewer instructions and equal time; the bench image has no perf, and a suite that records perf stat/perf record per side would turn such a gap into evidence instead of guesswork.
- 2026-12-15 (ISS-d0dh): Applying rustc's 'argument count mismatch' suggestions mechanically while moving the kernels into rizzdb-exec swapped same-typed arguments (&mut len/&mut charged, sums[0]/sums[1]); only debug_assert failures caught it. Moves that add a parameter to many call sites need a manual diff review of every edited call.
- 2026-12-15 (ISS-d0dh): The old-versus-new differential ran the new engine before the measured run, warming the block cache and doubling engine-wide counters; tests asserting cold reads or Bloom-probe counts failed only once the new engine covered aggregates. Shadow runs now go after the measured run where the statement allows it, but engine-wide counters (lsm_cache_stats) still count both engines.
- 2026-12-15 (ISS-kwcs): No benchmark suite joins tables, so the engine-ab gate cannot measure join slices on the bench host; joins were measured with an ad-hoc local plan. Add join queries (and a semi-join) to the items read.json or a join suite.
- 2026-12-15 (ISS-kwcs): The cloud session's stop hook asks to push the harness session branch, which AGENTS.md forbids (mainline only); every turn end repeats the conflict. Teach the hook to accept HEAD == origin/main.
- 2026-12-15 (ISS-rsr8): The engine differential has no way to list the statements the new engine does not cover: tallying them meant patching engine_diff.rs uncovered() by hand to append each statement to a file, and reverting before every commit. A RIZZDB_ENGINE_DIFF=list:<path> mode (or an uncovered-statement report at the end of a run) would make coverage work measurable.
- 2026-12-15 (ISS-rsr8): CI compat-smoke failed once in its setup step: apt-get update got 403 and 'no longer signed' from packages.microsoft.com (a repository the runner image ships, unused by the job), and needed a rerun of the failed job. Removing that source list before apt-get update (or updating only the PGDG list) would make the step independent of unrelated mirrors.
