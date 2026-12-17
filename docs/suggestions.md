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

- 2026-12-17 (ISS-0jtj): bench-smoke's plan comparison failed on every run (A/A included) since EXPLAIN ANALYZE output stopped having a blank line before 'Rows: N', and nobody noticed because its unit test feeds hand-written rows; a quick-scale A/A run of bench-smoke against the real binaries (seconds) in check-scripts or CI would catch format drift.
- 2026-12-17 (ISS-t21d): Running 'ruff format' on scripts/ rewrote check-closeout.py from 326 to 489 lines (the scripts are not ruff-formatted, only ruff-checked); the Tooling section could say which formatter, if any, applies to scripts/.
- 2026-12-17 (ISS-45bb): Inside docker build in a cloud session, rustup and npm fail TLS against the sandbox proxy (its CA is not in the build container), so a Dockerfile's own build stages cannot be verified locally; only stages fed by a build context can.
- 2026-12-17 (ISS-45bb): An inline Python step in a workflow (heredoc under run:) is not linted or run by check-scripts.py; a 'raise SystemExit(msg)' meant as a no-op exit 1 broke the first deploy. Lint or extract inline workflow Python, or run it in the push checks.
- 2026-12-17 (ISS-k1f1): A job condition that reacts to a cancelled dependency cannot be tested before GitHub actually cancels one; the macos-smoke retry shipped with a !cancelled() guard that skips it in exactly that case. Read GitHub's status-function semantics for needs-cancelled jobs before relying on them.
- 2026-12-17 (ISS-rphf): ADR-0082 row-lock conflicts in rizzdb-bench::slow (eshop) and scripts/verify-pg-compat.py (P4) were missed by push CI and only caught in nightly.yml because push CI skips slow bench tests and verify-pg-compat.py; running a fast eshop smoke or sharing Hermitage helpers between hermitage_elle.py and verify-pg-compat.py would catch these on push.
- 2026-12-17 (ISS-d87v): Saved $RIZZDB_BENCH_KEY in cloud sessions is proxy-injected as Authorization: Bearer while nexdb-bench-gw checks X-Bench-Key, returning HTTP 401 on direct curl; accepting Bearer on the gateway or documenting gh workflow run bench.yml as the primary cloud-session path would avoid the detour.
- 2026-12-17 (ISS-rphf): Single-threaded rizzdb-txn::diff harnesses (conflicts, facets) and rizzdb-bench::slow (experiments) hit ADR-0082 row-lock conflicts/self-deadlocks only in nightly.yml across 4 round-trips, and nextest's differentials/default profiles had no terminate-after timeout so the facets self-deadlock hung 4 nightly jobs for 30+ minutes; adding a per-test slow-timeout terminate-after in .config/nextest.toml and a fast diff smoke in push CI would fail fast and catch these before nightly.
- 2026-12-17 (ISS-rphf): Push CI only runs cargo check (not cargo test) for --cfg shuttle, so ADR-0082 write-conflict and HashMap non-determinism in shuttle_sim_bank_history_reproduces_and_holds_its_oracles were only caught on a 5th nightly.yml round-trip even though the entire 13-test shuttle suite runs in ~3s; running shuttle tests on push (or in check-closeout.py --pre-push) when rizzdb-txn changes would catch concurrency determinism bugs immediately.
