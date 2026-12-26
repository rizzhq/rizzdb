# Suggestion box

Friction and improvement ideas noticed while working: in the process, the tooling, the tests, the
instructions, or small things in the code (a name, a doc, a test seam). Add an entry as soon as
you notice something (`scripts/records.py suggest IS-XXXX "What happened, what it cost, what
would avoid it"`), and do not fix it outside your issue's scope.

What does not belong here: a defect, a missing feature or a performance idea for the engine.
File those as an issue (`scripts/records.py issue new`), with no milestone or with the one it
belongs to.

**Form.** One entry is one list item under `## Open`: the date, in parentheses the issue it was
found in (or what else gives the context), then the text. The text says what happened, what
it cost, and what would avoid it. It may wrap; indent continuation lines by two spaces.

```markdown
- 2026-12-04 (IS-0069): What happened and what it cost; what would avoid it.
```

**Triage at milestone close**
([process](development-process.md#delegation-and-the-users-checkpoints)): each issue-close report
still includes a 1-line `Friction / suggestions:` line (entries added, or `none`), and
`scripts/records.py check` prints the current open count. Full triage runs at milestone close: the
coordinator proposes a disposition for each open entry (an issue, a change of the process or the
tooling, merging it with another entry, or dropping it with a reason), and the user decides. The
commit that applies the decisions deletes those entries and names in its message where each one
went. An entry that stays open stays here. The git history holds the closed entries, and the
entries up to the first triage are in [archive/suggestions-2026-11.md](../records/archive/suggestions-2026-11.md).

## Open

- 2026-12-25 (IS-nw6x): Cold scripts/check-closeout.py --pre-push --build-only hit the 600 s hosted command cap at step [16/16] after bumping a workspace crate (roaring) across four Cargo profiles, forcing a warm resume; splitting --build-only or warning on 2-vCPU cloud devboxes would avoid mid-build timeouts.
- 2026-12-25 (IS-nw6x): Live benchmark dispatches hit three avoidable round-trips: bench.yml build job defaulted to dash in rust:slim-bookworm (fixed with defaults.run.shell: bash), eshop_crossdb.py still emitted INT4 for millisecond timestamps, and gce_startup.py suite_needs_cargo missed standing_table.py setup; linting container jobs for shell: bash and testing suite_needs_cargo against every suite fixture would catch these locally.
- 2026-12-25 (IS-nw6x): scripts/bench/manifest.py failed with HTTP 401 in the cloud devbox because benchgw.py sends X-Bench-Key while the saved network secret proxy swaps Authorization: Bearer, leaving docs/records/experiments/runs.tsv unrefreshed after GCE runs; supporting Authorization: Bearer on the bench gateway (or running manifest.py in bench.yml) would keep runs.tsv in sync.
- 2026-12-25 (IS-40v0): When HEAD only triggers non-CI workflows (e.g. Scripts on a test-only fix) and scripts/watch-ci.py falls back to the nearest commit that ran CI, it re-reports workflows on that older commit that already passed on HEAD (causing a false exit 1 after fixing Scripts); ignore fallback workflow runs whose workflow already succeeded on HEAD.
- 2026-12-26 (IS-4y0p): scripts/check-closeout.py --pre-push hit the 600 s hosted command cap at [20/21] after touching rizzdb-core, and the follow-up --pre-push --no-build still spent 37 s compiling rizzdb-server inside compat smoke; having --build-only prebuild rizzdb-server and passing --no-build through compat smoke would make split pre-push runs cleanly bounded.
- 2026-12-26 (IS-q3ye): rizzdb-demo-shop::pgwire_decoupled::lazy_demo_shop_starts_before_db_and_recovers_across_server_restart hit a 5.009s CPU-speed-sensitive nextest ci-profile timeout on GitHub Actions (1861/1862 passed); give pgwire_decoupled a dedicated slow-timeout override or reduce server restart work in that test.
- 2026-12-26 (IS-efwd): cargo xtask health scans git ls-files only, so newly split untracked module directories are silently omitted from Det-Struct/LOC until git add -N; including untracked non-ignored *.rs files (or warning when untracked .rs files exist) would prevent misleading intermediate health readings.
- 2026-12-26 (IS-4gf1): rizzdb_seed::for_seeds in crates/rizzdb-query/tests/diff/spill_oracle.rs ignores RIZZDB_SEED and runs all 4 fixed seeds (~30 s) before reaching the reproduced seed in for_each_seed; skipping fixed seeds (or checking RIZZDB_SEED inside for_seeds) when RIZZDB_SEED is set would make single-seed reproduction fast.
- 2026-12-26 (IS-4gf1): rizzdb-core::fast streaming_json_validation_and_extraction_use_o_depth_heap flaked once under parallel nextest load with 'validate_json must allocate 0 heap bytes (got 900)' because CountingAlloc is process-global and captures concurrent libtest harness allocations on the main thread; warming up or asserting thread-local allocations / tolerating libtest startup overhead would eliminate the flake.
- 2026-12-26 (IS-2rwv): New file crates/rizzdb-exec/src/window/spilled_frames.rs was untracked during local check-closeout.py --pre-push so xtask health --check skipped it and CI failed on the // mem-bounded: ratchet; also EXEC_SUBQ_FILES in tools/xtask/src/health.rs enumerates window/*.rs filenames explicitly instead of matching the window/ directory prefix, misclassifying spilled.rs and spilled_frames.rs into exec-core.
