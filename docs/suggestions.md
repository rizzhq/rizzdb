# Suggestion box

Friction and improvement ideas noticed while working: in the process, the tooling, the
instructions, or small things in the code (a name, a doc, a test seam). Add an entry as soon as
you notice something, and do not fix it outside your issue's scope.

What does not belong here: a defect, a missing feature or a performance idea for the engine.
File those as an issue (`scripts/records.py issue new`), with no milestone or with the one it
belongs to.

**Form.** One entry is one list item under `## Open`
- 2026-12-06 (ISS-0124; the Cloud Run job `cmp-1206-1`): the gateway's `GET /jobs/RUN`
  answered `results: 0` for a completed execution (45 of 45 tasks succeeded) whose result
  lines are in Cloud Logging (`jsonPayload.run="cmp-1206-1"` finds them with `gcloud logging
  read`). `job_results` in `scripts/bench/gateway/main.py` reads one page of `entries:list`
  with no time bound; the API may answer an empty page with a `nextPageToken`. Suggested:
  follow `nextPageToken`, and bound the filter by the launch's time.
: the date, in parentheses the issue it was
found in (or what else gives the context), then the text. The text says what happened, what
it cost, and what would avoid it. It may wrap; indent continuation lines by two spaces.

```markdown
- 2026-12-04 (ISS-0069): What happened and what it cost; what would avoid it.
```

**Triage at each issue close** ([process](development-process.md#delegation-and-the-users-checkpoints)):
the coordinator's close report lists the entries added since the last close, with a proposed
disposition for each: an issue, a change of the process or the tooling, merging it with
another entry, or dropping it with a reason. The user decides. The commit that applies the
decisions deletes those entries and names in its message where each one went. An entry that
stays open stays here. The git history holds the closed entries, and the entries up to the
first triage are in [archive/suggestions-2026-11.md](archive/suggestions-2026-11.md).

## Open

- 2026-11-26 (MS-0004): `cargo test --doc --workspace` (full checks) runs zero doctests: every
  doc block in the crates is `text` or `ignore`. Either add one compiling example
  (create, write, query, reopen) on `rizzdb`, or drop the command from the checks.
- 2026-11-26 (MS-0004): later ADRs promised "an amendment note on acceptance" on earlier ones
  (0011, 0012, 0013, 0015, 0016, 0018, 0022, 0030), and those notes were never written. ADR-0041
  amended ADR-0024 one commit late. `scripts/records.py check` could require that an ADR which
  amends another (its text or `amends`) is listed in that ADR's `amended-by`, and the missing
  notes could be written.
- 2026-11-26 (MS-0004): the script lint is not the same everywhere. `AGENTS.md`'s setup line
  installs `ruff` unpinned, while `scripts.yml` pins `ruff==0.16.9`, and ruff's default rules
  change between releases. The cloud environment has no `shellcheck` (hence
  `CHECK_SCRIPTS_SKIP_SHELLCHECK=1`). The gateway's self-test fakes `flask` and `google-auth`
  because neither is installed. Pin `ruff` in `AGENTS.md` too, install `shellcheck` from the
  environment's setup script, and run the self-test in a venv built from the gateway's
  `requirements.txt`.
- 2026-11-26 (MS-0004): the cloud checkout is shallow (50 commits on 2026-12-04), so `git log`,
  `git bisect` and `scripts/check-move.py` on older commits need `git fetch --deepen`. Fetch
  with more depth in the environment's setup, or say so in `AGENTS.md`.
- 2026-11-26 (MS-0004): several agents in one checkout share its index, its `target/`, its
  disk and its pushes. A path staged by one agent rode in another's commit (`411992c`,
  `a75db17`). A measurement binary was built with another agent's uncommitted changes. One
  agent's push published another's unpushed commits. `target/debug` reached 29–51 GB and
  filled the disk allowance twice. Two worktrees sharing one `CARGO_TARGET_DIR` left stale
  artifacts that looked up to date. If agents work in parallel again, the process should give
  each agent its own worktree and target directory, have only the coordinator merge and push,
  and clean superseded artifacts.
- 2026-11-26 (MS-0004): on the shared 4-vCPU session host, timing guards cannot be decided.
  The same binary differs by 15–20 % between 5-run sets, and by 2–4 % even between 101-run
  paired sets. A 3 % guard, or five one-second rounds against a 5–10 % difference, only reads
  noise. The 200-run load rule cannot reproduce a microsecond-wide race either (0 of 600 runs
  before item 21's fix). The Measurements section could ask such a guard to name the smallest
  difference it must detect and to use an A/A control (or the measurement host). It could also
  accept a temporary delay probe in the race window as pre-fix evidence, and name the busy-loop
  load (`2 × nproc` loops), since `stress-ng` is not installed.
- 2026-11-27 (MS-0004): the e-shop harness counts a paced query's skipped slots by the
  `measuring` flag at the query's end. A query that straddles the window's start or end
  therefore adds or drops slots outside the window (4 of 200 runs under load). Counting slots
  by their scheduled time inside the window would not depend on load. (Not re-checked on
  2026-12-04.)
- 2026-11-27 (MS-0004): the column scan's memtable order ("active, then frozen newest first",
  `ColumnScanInput`'s doc) is not visible in its rows: `scan_equals_merge_all` still passes
  when the order is reversed. A counter test or a doc note would settle whether the order is a
  requirement.
- 2026-11-28 (MS-0004): no per-push check builds the documentation, so a broken intra-doc
  link (a public item linking a private one) passes the per-push checks and the review, and
  fails only in the full checks' `cargo doc -D warnings`. A warm workspace `cargo doc` takes
  about 10 s; it could join the per-push list and CI's push job.
- 2026-11-28 (MS-0004): `cargo xtask check-disallowed` refuses a cfg that names both `test` and
  the `testing` feature. That leaves no gate for a test helper that loom models also use
  (the `LogWriter` family): the feature alone compiles it into the plain library under loom.
  Allowing `any(test, all(feature = "testing", not(loom)))` explicitly would cover it.
- 2026-11-29 (MS-0004): `try_attach` (`rizzdb-index/src/attach.rs`) tells the handover's last
  attempt from the others only by `max > bound` (the caller passes `usize::MAX`), and the
  mutation cap's Retry-or-Overflow choice depends on that too. A `last_attempt: bool`
  parameter would say it directly.
- 2026-11-30 (MS-0004): the bench gateway's bootstrap still ends with
  `exec bash scripts/bench/gce-startup.sh`, so that shim must stay in front of
  `gce_startup.py`. At the gateway's next deploy, the bootstrap could run
  `python3 scripts/bench/gce_startup.py` when the clone has it, and the shim could then go
  once no measured commit predates the port.
