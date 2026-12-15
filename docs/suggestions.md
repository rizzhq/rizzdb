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
