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

**Triage at milestone close or ≥ 5 open entries**
([process](development-process.md#delegation-and-the-users-checkpoints)): each issue-close report
still includes a 1-line `Friction / suggestions:` line (entries added, or `none`), and
`scripts/records.py check` prints the current open count. Full triage runs at milestone close or
once 5 or more open entries accumulate (whichever comes first): the coordinator proposes a
disposition for each open entry (an issue, a change of the process or the tooling, merging it with
another entry, or dropping it with a reason), and the user decides. The commit that applies the
decisions deletes those entries and names in its message where each one went. An entry that stays
open stays here. The git history holds the closed entries, and the entries up to the first triage
are in [archive/suggestions-2026-11.md](archive/suggestions-2026-11.md).

## Open

- 2026-12-11 (ISS-b5rm): scripts/check-closeout.py --fast does not compile-check #[cfg(loom)] or #[cfg(shuttle)] tests, so internal signature changes in rizzdb-txn (like ConflictTable::record) can slip past --fast and fail only in nightly.yml's loom step; consider a fast cargo check --lib --tests under --cfg loom / --cfg shuttle when rizzdb-log/lsm/index/txn change.
- 2026-12-11 (ISS-z1w5): The cloud image had libpq but no PostgreSQL server. The pgserver Python wrapper rejected the runtime directory ownership even with a private XDG_RUNTIME_DIR, so the review used its bundled initdb and postgres directly. Document a private Unix-socket reference setup for SQL differentials.
- 2026-12-11 (ISS-z1w5): The compatibility matrix groups LISTEN, UNLISTEN and NOTIFY with supported pool commands even though the wire parser rejects them. Split the capability row and verify matrix examples against the server to avoid misleading application migrations.
- 2026-12-11 (ISS-6y3w): Debug-mode parser stack frames sit right near the 2 MiB default thread stack limit under MAX_EXPR_DEPTH (adding one branch in parse_postfix triggered SIGABRT in adversarial_sql_never_panics_and_respects_budgets_smoke); consider auditing/boxing recursive SqlExpr parser frames or enforcing a tighter debug stack guard.
- 2026-12-12 (ISS-mstp): CI fast job on 8209c43 flaked on unrelated rizzdb-log::sim::tests::measured_holds_name_the_longest_operation (0.009s); likely wall-clock sensitivity under CI runner load.
