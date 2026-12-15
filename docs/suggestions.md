# Suggestion box

Friction and improvement ideas noticed while working: in the process, the tooling, the tests, the
instructions, or small things in the code (a name, a doc, a test seam). Add an entry as soon as
you notice something (`scripts/records.py suggest ISS-XXXX "What happened, what it cost, what
would avoid it"`), and do not fix it outside your issue's scope.

What does not belong here: a defect, a missing feature or a performance idea for the engine.
File those as an issue (`scripts/records.py issue new`), with no milestone or with the one it
belongs to.

**Form.** One entry is one list item under `## Open`: the date, in parentheses the issue it was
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

- 2026-12-15 (ISS-z1aa): rizzdb_seed::for_seeds prints a 'cargo nextest run' reproduce hint that omits --cfg shuttle / CARGO_TARGET_DIR=target/shuttle, so it is wrong for shuttle-only tests; the helper could take the reproduce command from the caller.
- 2026-12-15 (ISS-z1aa): xtask check-disallowed (the '// lock:' marker for raw std locks) only ran at pre-push, after the shuttle suite already passed; a per-crate quick lint command in docs/testing.md would catch it during iteration.
- 2026-12-15 (ISS-jazp): rizzdb-server tests enable rizzdb-query's testing feature (and so the type oracle) only through workspace feature unification: 'cargo nextest run -p rizzdb-server <test>' passed while the same test failed under --workspace; rizzdb-server's dev-dependencies should enable rizzdb-query/testing so a per-crate reproduce matches CI.
- 2026-12-15 (ISS-jazp): scripts/fetch-refs.py --help does not print usage; it runs the full reference fetch/update of every repository.
- 2026-12-15 (ISS-jazp): scripts/verify-pg-compat.py cannot run as root (initdb refuses), which is the default in cloud sessions; it needed runuser with a throwaway user, and the only local server is PostgreSQL 16, where 8 pg_regress checks (FK RESTRICT SQLSTATE, LEFT/RIGHT with INT_MIN) differ from 19. docs/testing.md could document a non-root, PG-16-tolerant local run.
- 2026-12-15 (ISS-jazp): Two git worktrees at different commits sharing one CARGO_TARGET_DIR produced a bogus compile error (a method 'not found' that exists in source); per-worktree target dirs fixed it. Worth a line in docs/testing.md for parent-commit oracle checks.
- 2026-12-15 (ISS-jazp): docs/postgresql-compatibility.md still described PostgreSQL select_div_scale division after ISS-8jzr changed it; the closeout reminders do not point at the compatibility record when ADR-0026/0058 semantics change.
- 2026-12-15 (ISS-vtqh): Rust's allocation-failure abort prints a backtrace that allocates; a hard allocator cap that stays set makes the backtrace itself fail ('skipping backtrace printing to avoid potential recursion'), hiding where a cap overrun happened. The cap now lifts on its first failure; note it for any future allocator hook.
- 2026-12-15 (ISS-vtqh): libtest prints 'test <name> ... ' without a newline before a --nocapture test's first stdout line, so a child-process protocol keyed on line starts silently parsed nothing; parse markers anywhere in a line.
- 2026-12-15 (ISS-vtqh): Engine caches (block cache, row cache) fill to their default budgets on first touch and were the bulk (~100 MB) of a statement's measured heap; any per-statement memory measurement must set small cache budgets and warm them first, which no test helper does today.
- 2026-12-15 (ISS-vtqh): check-closeout.py --pre-push does not run the release differentials' unit 'mod diff' suites (e.g. rizzdb-txn colscan_tests), which pin the column scan's slice structure; a colscan change passed pre-push and failed 6 of them. A colscan-touching change should run --differentials before push, which the docs do not say.
- 2026-12-15 (ISS-steg): rizzdb-experiment accepts and silently ignores flags a subcommand does not read: the MS-0029/MS-0032 protocol passed eshop-analytics --storage column --reps 7, neither of which eshop-analytics reads (it always uses column storage and WARM_RUNS=5). Unknown flags per subcommand should be an error.
- 2026-12-15 (ISS-steg): Wall-clock A/B on the 4-vCPU cloud devbox is too noisy for a 10% gate even with interleaved rounds: the same d0e84d44 binary measured sql_pk_in_50 at 0.16 and 0.30 ms in runs minutes apart, and a 5-round interleaved A/B flagged +16% to +37% regressions and -25% DML speedups that callgrind showed as -0.9% to +3.1% and 0% instructions. bench-smoke.py could offer a callgrind mode for the sqlbench queries (instructions per run, empty plan subtracted) so a sub-millisecond A/B is decisive on such hosts.
- 2026-12-15 (ISS-vtqh): Exit criterion 2 (run each oracle on the commit before a fix and on the fix) took a hand-made port per oracle and commit: a saved git diff applied with git apply for the type oracle, copied peak.rs and tests/resource/main.rs for the resource oracle, a worktree and a separate CARGO_TARGET_DIR, about 10 minutes of setup per commit. A script that runs a named oracle's current test files on a given commit (worktree, port, build, run, report) would make such criteria a one-line check.
- 2026-12-15 (ISS-jazp): The ISS-jazp Outcome cited the parent commits it ran on (9afae87, 57f4614) beside the issue ids as 'ISS-8jzr (9afae87)', which reads as the fix commits (9afae87 is ISS-f2v5's fix; ISS-8jzr is 2be412a). Parent-commit evidence should always name both: 'parent 9afae87 of the ISS-8jzr fix 2be412a'.
- 2026-12-15 (ISS-vtqh): The resource oracle takes 63 s in the nightly 'full' job (nextest SLOW at 60 s, about the same as locally: 4 seeds x 400 cases in child processes), the longest single test in the workspace run; the default profile has no terminate-after, so a hang there would only end at the job timeout. A per-binary slow-timeout with terminate-after (e.g. 60 s x 4) in .config/nextest.toml would bound it.
