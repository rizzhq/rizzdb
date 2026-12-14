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

- 2026-12-13 (ISS-7rva): xtask ADR-0041 hidden-method lint matches bare token '.cancel' in rizzdb-query, causing false positives on local ExecCtx/BudgetGuard fields and methods unrelated to rizzdb-txn.
- 2026-12-13 (MS-0029): Missing ADRs/amendments slipped past the non-blocking issue-close reminder: ISS-7rva introduced BoundedDecodeSink, ExecCtx, CancelToken, and EnsureCooperative across rizzdb-lsm and rizzdb-query with no ADR (and earlier MS-0028 issues ISS-acg9, ISS-d4xj, and ISS-htvw lack ADR-0030/ADR-0046/regex entries). Backfill ADR for ISS-7rva (and ADR-0030 amendment for ISS-acg9) and tighten issue-close ADR enforcement so agents cannot silently skip the ADR check.
- 2026-12-14 (ISS-9b60): scripts/check-closeout.py --differentials cold [profile.differentials] rebuild exceeds the 600s hosted non-daemon command cap on cloud devboxes after rizzdb-core changes; consider a --differentials --build-only / --no-build split or incremental target caching.
- 2026-12-14 (ISS-k7nq): SimVfs uses std::sync::Mutex so calling it from #[cfg(loom)] tests mutates file state outside Loom's causal graph and causes spurious Store-Load reorderings on adjacent atomics; document this or provide a shared Loom-instrumented in-memory Vfs test helper.
- 2026-12-14 (MS-0029): Closeout performance checks against a pre-milestone baseline required an ad-hoc scratch script (run_ms0029_baseline.py) over oltp-embedded, fts-probe, eshop-analytics, and rizzdb-sqlbench; add an in-repo scripts/bench-smoke.py with JSON diff vs baseline to catch SQL hot-path regressions early (like ISS-sxar).
- 2026-12-14 (MS-0029): docs/milestones/0029 cited 'live PG 16' while nightly.yml runs live PostgreSQL 19; keep milestone templates/checklists synced with the active CI PostgreSQL major version.
- 2026-12-14 (MS-0029): Repeated blind Red-Team rounds surfaced pre-existing unchunked multi_get/fetch_rows_columns/index_read loops missing BudgetGuard or check_query_cancel(); extend tools/xtask check-disallowed or add a targeted audit lint for multi-row scan/fetch loops.
- 2026-12-14 (MS-0029): Watching ~19-minute nightly.yml workflow_dispatch runs via gh run watch repeatedly hits the 600s hosted non-daemon command cap, requiring manual resume chunks; consider adding a --workflow nightly.yml mode or resumable status summary to scripts/watch-ci.py.
