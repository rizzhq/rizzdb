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

- 2026-12-25 (IS-xmnm): Cold toolchain-bump --pre-push exceeded the 600s hosted command cap at step 20/21 because rustdoc/experimental/loom/shuttle/rizzdb-bench all rebuilt fresh under 1.100.1; supporting --build-only/--no-build on --pre-push (like --pre-nightly) would prevent 600s caps on cold builds.
- 2026-12-25 (IS-s8mr): Deploy demo (deploy-demo.yml) raced its own rizzdb-server:latest push: rizzdb-demo-db's systemd timer restarted rizzdb-server during gcloud run services update, causing PgShopApp::connect to panic on transient Connection refused (os error 111) without retry. Add startup retry backoff in rizzdb-demo-shop or push rizzdb-server:latest after Cloud Run rollout.
- 2026-12-25 (IS-knzh): Nightly closeout required an extra 16-minute round-trip because slow_ tests (facade_and_server, lsm_checkpoint_wal) and RIZZDB_LSM_TINY=1 lazy BlockCache growth in drift_oracle/alloc_telemetry are outside --pre-push; adding a fast --lsm-tiny smoke flag or running targeted RIZZDB_LSM_TINY=1 checks before triggering nightly.yml would catch these locally.
- 2026-12-25 (IS-knzh): verify-pg-compat.py failed on rotating daily seed 20261351 in having-tlp because _rows_equivalent lacked a DEC-vs-DEC tolerance for PostgreSQL variable-scale AVG(DECIMAL) (20 digits when 0 < |x| < 1) vs RizzDB fixed 16-digit DECIMAL(38, 16); fixed in verify-pg-compat.py with unit tests in verify_pg_compat_test.py.
