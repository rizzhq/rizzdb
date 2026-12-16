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
- 2026-12-16 (ISS-b98m): DML regressions of the new engine (dml_* up to +53%, fts_update_docs +189%) surfaced only in the bench host's engine-ab run after all of the issue's code was pushed; no local or push check runs an old-vs-new A/B of the write suites. A local 'bench-smoke.py --suites sql --env RIZZDB_ENGINE=new' step reproduced them in minutes and could be part of a slice's gate before the bench host.
- 2026-12-16 (ISS-b98m): Devboxes have no perf or other sampling profiler; valgrind's callgrind is installed and works on release builds with CARGO_PROFILE_RELEASE_DEBUG=line-tables-only, but docs/testing.md and the perf guidance do not mention it, so finding it took trial and error.
- 2026-12-16 (ISS-b98m): Setting work aside with 'git stash' leaves new untracked files in place, and a later 'git add -A' committed one (and a stray downloaded wheel) to main, needing a removal commit. Use 'git stash -u' and stage paths explicitly; a .gitignore entry for *.whl would also have caught it.
- 2026-12-16 (ISS-k3xb): rizzdb-server fuzz_corpus_pgwire_protocol_replay_and_mutations failed once in a full-workspace nextest run right after a container restart (0.72 s against its usual 0.05 s) and passed in four reruns; the failure output was not kept, so its time-bounded section under load is the likely cause. CPU-speed-sensitive; worth printing the seed and elapsed budget on failure.
- 2026-12-16 (ISS-k3xb): Uncommitted multi-file work is fragile: 'git checkout <file>' to drop a temporary diagnostic patch silently wiped real edits twice; keep diagnostic patches as files and drop them with 'git apply -R', or document a scratch-patch workflow in docs/testing.md.
- 2026-12-16 (ISS-f7e6): Adding a bench suite needs its fixture cases in scripts/tests/fixtures/gce_startup_suites.json, but no tool records them: the cases were produced by an ad-hoc script driving gce_startup_suites_test.run_like_the_recording; a 'record SUITE' entry point in the test module would make this a one-liner.
- 2026-12-16 (ISS-91rr): Finding which statements the new engine leaves uncovered needs a hand-applied patch to engine_diff.rs (TMP_UNCOVERED tally) and a full workspace run; a supported RIZZDB_ENGINE_DIFF=tally:<path> mode would make the coverage list a one-command report.
- 2026-12-16 (ISS-f7e6): bench-smoke's fts/fts_update_docs times only 50 single-row UPDATEs in one transaction (about 1.5 ms in all), so the A/A half alone moves it up to 18% (engine-ab-11): a gate metric that short cannot hold a 10% bar; time more updates or repeat the loop
- 2026-12-16 (ISS-f7e6): engine-ab's oltp/2d runs 50,000 reads, the engine-profile suite 1,000,000: at 1M reads the new engine was at parity on the host (engine-profile-2) while engine-ab-10 measured +14.5%, so the profile suite does not reproduce the gate's own measurement; run the profile at the gate's scale too
- 2026-12-16 (ISS-dhc0): cargo xtask count-lines failed ('test file not in test_files: crates/rizzdb-exec/src/tests.rs') since rizzdb-exec was created, unnoticed because no CI job or closeout step runs it; the milestone's line-count exit criterion depends on it. Run count-lines (or its classification check) in pre-push/CI.
- 2026-12-16 (ISS-dhc0): engine-ab put fts_update_docs at +37% (A/A) and +77% (A/B) in engine-ab-14, while engine-fts-1 measured +9.3% (6 interleaved runs each, nothing else running) on the same host and commit: inside bench-smoke the 1.5 ms metric runs right after oltp-embedded and moves with whatever that run leaves behind (likely disk writeback hitting the commit's fsync, not verified). Time fts updates on their own or over more statements before gating on them.
- 2026-12-16 (ISS-k3cj): The old-vs-new differential runs its new-engine shadow inside the measured statement's memory pool and engine-wide index counters (ordered_entries_asked), so a change to the new engine's plan alone fails old-engine tests (ordered_index_early_stop_filter_limit, range_scans_stream_within_the_query_pool). Give the shadow its own pool and stop it counting index entries.
- 2026-12-16 (ISS-1rk4): The old-vs-new differential ran its shadow under ExecCtx::unbounded(), which has no cancel token, so cancel and timeout tests hung in default mode once the new engine read in order with a filter; the hang looked like a slow test until traced. Shadow runs should always inherit the statement's cancel token (now ExecCtx::unmetered()), and a test that waits on a cancel should fail fast with a message rather than hit the nextest timeout.
- 2026-12-16 (ISS-1rk4): Several plan-shape tests (order_by_nulls, json_path_operators, the JSON top-N parity, the bitmap-intersection candidates=0 check) assert one engine's plan text on 3-5 row tables or exact operator names, so porting a read meant restating tests rather than only passing them. Plan-shape tests should use enough rows that the cost model's choice is not a tie, and assert the read class (index vs scan, prefiltered or not) rather than an engine-specific operator name.
- 2026-12-16 (ISS-zsh6): cargo xtask count-lines keeps a hand-written list of test files under crates/*/src (TEST_FILES); deleting one of them makes count-lines fail until the list is edited too. Derive the list (e.g. files named *tests*.rs or loom/test modules) or ignore missing entries.
- 2026-12-16 (ISS-zsh6): compat-smoke.py skips everything, including the ORM suites (verify-orm-compat.py), when PostgreSQL 19 binaries or a non-root user are missing, although the ORM suites need only rizzdb-server and psycopg/sqlalchemy. On a cloud devbox the pre-push matrix therefore missed a correlated CASE regression in SQLAlchemy's column reflection that push CI caught. Run the ORM part whenever its own prerequisites are present.
- 2026-12-16 (ISS-zsh6): The bench gateway's daily launch limit (12) was reached before the issue's closing engine-ab run, which blocked the performance gate for a day. Repeated A/B runs to separate noise from regressions (engine-ab A/A halves differ by up to 37%) spend most of the daily budget; a cheaper rerun of only the flagged metrics, or a quieter A/A, would leave room for the closing run.
